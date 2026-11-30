use actix_cors::Cors;
use actix_web::{
    App, HttpServer,
    middleware::{Compress, Condition, ErrorHandlers, Logger},
};

#[cfg(not(feature = "swagger"))]
use actix_web::web;

#[cfg(feature = "swagger")]
use paperclip::{
    actix::{OpenApiExt, web},
    v2::models::DefaultApiRaw,
};

use crate::server::json_error::default_error_handler;

use super::threads;

use super::stats::{
    AppDataWrapper, BaseStats, DEFAULT_UNFINISHED_REQUESTS_WARNING, StatsPresenter, StatsWrapper,
    default_healthcheck_handler, default_readiness_handler, default_stats_handler,
};

pub struct Serwus<'a> {
    bind_address: &'a str,
    app_port: &'a str,
    run_env: &'a str,
    #[cfg(feature = "swagger")]
    swagger_mount: &'a str,
    #[cfg(feature = "swagger")]
    swagger_spec: DefaultApiRaw,
    json_errors: bool,
    compress: bool,
    access_log: bool,
    unfinished_requests_warning: usize,
}

impl Default for Serwus<'_> {
    fn default() -> Self {
        Serwus {
            bind_address: "0.0.0.0",
            app_port: "8000",
            run_env: "dev",
            #[cfg(feature = "swagger")]
            swagger_mount: "/swagger",
            #[cfg(feature = "swagger")]
            swagger_spec: DefaultApiRaw::default(),
            json_errors: false,
            compress: false,
            access_log: true,
            unfinished_requests_warning: DEFAULT_UNFINISHED_REQUESTS_WARNING,
        }
    }
}

impl<'a> Serwus<'a> {
    pub fn set_bind_address(mut self, bind_address: &'a str) -> Self {
        self.bind_address = bind_address;
        self
    }

    pub fn set_app_port(mut self, app_port: &'a str) -> Self {
        self.app_port = app_port;
        self
    }

    pub fn set_run_env(mut self, run_env: &'a str) -> Self {
        self.run_env = run_env;
        self
    }

    #[cfg(feature = "swagger")]
    pub fn set_swagger_mount(mut self, swagger_mount: &'a str) -> Self {
        self.swagger_mount = swagger_mount;
        self
    }

    #[cfg(feature = "swagger")]
    pub fn set_swagger_spec(mut self, swagger_spec: DefaultApiRaw) -> Self {
        self.swagger_spec = swagger_spec;
        self
    }

    #[cfg(feature = "swagger")]
    pub fn set_swagger_info(
        mut self,
        pkg_name: impl Into<String>,
        pkg_version: impl Into<String>,
        pkg_description: impl Into<String>,
    ) -> Self {
        self.swagger_spec.info.title = pkg_name.into();
        self.swagger_spec.info.version = pkg_version.into();
        self.swagger_spec.info.description = Some(pkg_description.into());
        self
    }

    // Replaces default error handlers with custom one that
    // any non-JSON error wraps into JSON with GenericError schem
    pub fn json_errors(mut self) -> Self {
        self.json_errors = true;
        self
    }

    /// Compresses the responses of the whole service - the routes of `configure_app` and
    /// serwus's own - with what the client accepts (`Accept-Encoding`: brotli, gzip, zstd),
    /// rather than wrapping every scope in `Compress`.
    pub fn compress(mut self) -> Self {
        self.compress = true;
        self
    }

    /// Doesn't log every request (`actix_web::middleware::Logger`), e.g. when a reverse proxy
    /// in front of the service keeps its own access log.
    pub fn without_access_log(mut self) -> Self {
        self.access_log = false;
        self
    }

    /// Logs a warning when more than `limit` requests are still unfinished after one of them
    /// finishes ([`DEFAULT_UNFINISHED_REQUESTS_WARNING`] by default). A service expecting heavy
    /// traffic can raise it, e.g. to 1000.
    pub fn unfinished_requests_warning(mut self, limit: usize) -> Self {
        self.unfinished_requests_warning = limit;
        self
    }

    pub async fn start<D, T, F, C>(
        self,
        prepare_app_data: impl Fn() -> T + Sized,
        configure_app: F,
        cors_factory: C,
    ) -> std::io::Result<()>
    where
        D: AppDataWrapper + 'static,
        T: StatsPresenter<D> + 'static + Clone + Send + Sync,
        F: Fn(&mut web::ServiceConfig) + Send + Clone + 'static + Sized,
        C: Fn() -> Cors + Send + Clone + 'static,
    {
        crate::load_env();

        #[cfg(feature = "tracing")]
        super::tracing::register_tracing();

        #[cfg(not(feature = "tracing"))]
        match crate::logger::init_logger() {
            Ok(_) => log::info!("Logger has been initialized"),
            Err(_) => log::error!("Error logger initialization"),
        };

        let numthreads = threads::num_threads();
        log::info!("Configuring for {numthreads} threads");

        let app_data = web::Data::new(prepare_app_data());
        let stats = web::Data::new(BaseStats::default());

        #[allow(unused)]
        let prod_env = self.run_env == "prod";

        #[cfg(feature = "swagger")]
        let swagger_mount = self.swagger_mount.to_string();

        let address = socket_address(self.bind_address, self.app_port);
        log::info!("Starting HTTP server on {address}");
        #[allow(clippy::let_and_return)]
        HttpServer::new(move || {
            let app = App::new()
                .app_data(app_data.clone())
                .app_data(stats.clone())
                .route(
                    "_healthcheck",
                    actix_web::web::get().to(default_healthcheck_handler),
                )
                .route(
                    "_ready",
                    actix_web::web::get().to(default_readiness_handler::<T, D>),
                )
                .route(
                    "_stats",
                    actix_web::web::get().to(default_stats_handler::<T, D>),
                );

            #[cfg(feature = "prometheus")]
            let app = app.route(
                "_prometheus",
                actix_web::web::get().to(super::prometheus::prometheus_stats_handler::<T, D>),
            );

            #[cfg(feature = "metrics")]
            let app = app.wrap(super::metrics::middleware::Metrics).route(
                "metrics",
                actix_web::web::get().to(super::metrics::handler::metrics),
            );

            #[cfg(feature = "swagger")]
            let app = if prod_env {
                app.wrap_api()
            } else {
                app.wrap_api_with_spec(self.swagger_spec.clone())
                    .with_json_spec_at(&format!("{swagger_mount}_spec"))
                    .with_swagger_ui_at(&swagger_mount)
            };

            // If you added the "v3" feature, you can also include
            // .with_json_spec_v3_at("/api/spec/v3")
            #[cfg(feature = "openapi_v3")]
            let app = app.with_json_spec_v3_at(&format!("{swagger_mount}_spec_v3"));

            let app = app.configure(configure_app.clone());

            let app = app
                .wrap(cors_factory())
                .wrap(
                    StatsWrapper::default()
                        .unfinished_requests_warning(self.unfinished_requests_warning),
                )
                .wrap({
                    let error_handlers = ErrorHandlers::new();

                    if self.json_errors {
                        error_handlers.default_handler(default_error_handler)
                    } else {
                        error_handlers
                    }
                })
                // Outside of the error handlers, so their bodies are compressed too
                .wrap(Condition::new(self.compress, Compress::default()));

            #[cfg(feature = "tracing")]
            let app = app.wrap(tracing_actix_web::TracingLogger::<
                super::tracing::TracingSpanBuilder,
            >::new());

            let app = app.wrap(Condition::new(self.access_log, Logger::default()));

            #[cfg(feature = "swagger")]
            let app = app.build();

            app
        })
        .workers(numthreads)
        .bind(&address)
        .unwrap_or_else(|error| panic!("Can't bind {address}: {error}"))
        .run()
        .await
    }
}

/// `address:port` for [`HttpServer::bind`], with an IPv6 address in brackets.
fn socket_address(address: &str, port: &str) -> String {
    if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]:{port}")
    } else {
        format!("{address}:{port}")
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::socket_address;

    #[test]
    fn ip_addresses_bind_as_written() {
        let parsed = |address: &str| socket_address(address, "8080").parse::<SocketAddr>();

        assert_eq!(
            parsed("0.0.0.0"),
            Ok(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)))
        );
        assert_eq!(
            parsed("127.0.0.1"),
            Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, 8080)))
        );
        assert_eq!(
            parsed("::1"),
            Ok(SocketAddr::from((Ipv6Addr::LOCALHOST, 8080)))
        );
        assert_eq!(
            parsed("[::1]"),
            Ok(SocketAddr::from((Ipv6Addr::LOCALHOST, 8080)))
        );
    }

    #[test]
    fn host_name_stays_as_it_is() {
        assert_eq!(socket_address("localhost", "8000"), "localhost:8000");
    }
}

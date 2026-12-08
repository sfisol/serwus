//! Few helpers for spawning and configuring service in actix ecosystem.

pub mod app_data;
mod builder;
pub mod form;
pub mod json_error;
#[cfg(feature = "metrics")]
pub mod metrics;
#[cfg(feature = "prometheus")]
pub mod prometheus;
pub mod stats;
#[cfg(feature = "tracing")]
pub mod tracing;

use actix_cors::Cors;
use actix_http::Request;
use actix_service::Service;
use actix_web::{App, Error, body::BoxBody, dev::ServiceResponse, http, test};

#[cfg(not(feature = "swagger"))]
use actix_web::web;

#[cfg(feature = "swagger")]
use paperclip::actix::{OpenApiExt, web};

use super::threads;

pub use app_data::{DefaultAppData, default_app_data};
pub use builder::Serwus;

/// Use this Cors builder if you want to send wildcard and allow default set ot http methods and headers
/// (with `chunked_upload`, the headers of a part of a file too)
pub fn default_cors() -> Cors {
    let headers = [
        http::header::AUTHORIZATION,
        http::header::ACCEPT,
        http::header::CONTENT_TYPE,
    ];
    #[cfg(feature = "chunked_upload")]
    let headers = {
        use crate::utils::chunked_upload::{CHUNK_ID, CHUNK_OFFSET, CHUNK_TOTAL};
        headers
            .into_iter()
            .chain([CHUNK_ID, CHUNK_OFFSET, CHUNK_TOTAL])
    };
    Cors::default()
        .send_wildcard()
        .allowed_methods(vec!["GET", "POST", "PUT", "DELETE", "OPTIONS"])
        .allowed_headers(headers)
        .max_age(3600)
}

pub async fn test_init<T, F>(
    prepare_app_data: impl Fn() -> T,
    configure_app: F,
) -> impl Service<Request, Response = ServiceResponse<BoxBody>, Error = Error>
where
    T: 'static,
    F: Fn(&mut web::ServiceConfig),
{
    let app_data = prepare_app_data();

    #[allow(clippy::let_and_return)]
    test::init_service({
        let app = App::new();

        #[cfg(feature = "swagger")]
        let app = app.wrap_api();

        let app = app.app_data(app_data).configure(configure_app);

        #[cfg(feature = "swagger")]
        let app = app.build();

        app
    })
    .await
}

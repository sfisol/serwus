<!-- markdownlint-configure-file { "no-duplicate-heading": { "siblings_only": true } } -->

<!-- markdownlint-disable-next-line first-line-h1 -->
## 0.2.9 - 2026-12-11

### Breaking

* `jsonwebtoken` 12: `encode_jwt` and `FromEncoded::from_encoded` return its `errors::Error`.
  Fixes RUSTSEC-2023-0071, RUSTSEC-2026-0387 and RUSTSEC-2026-0620 with the `auth` feature.
* Encoding and decoding with an empty `KnowSecret::get_secret` fail with `InvalidKeyFormat`.

### Added

* `chunked_upload` feature - `utils::chunked_upload`: files uploaded in parts straight to disk,
  resumed after a cut-off part (`ChunkedUpload`); `default_cors` allows the `Chunk-*` headers.
* `server::form` - a form posted by a browser or sent as JSON by an app (`FormFields`),
  answered with `303 See Other` or JSON (`form_redirect`, `see_other`, `encode_location`).
* `Serwus::unfinished_requests_warning` and `StatsWrapper::unfinished_requests_warning` - the
  number of unfinished requests above which a warning is logged.
* `Serwus::without_access_log` - turns off the access log (`actix_web::middleware::Logger`).

### Changed

* "Number of unfinished requests" is logged above 100 unfinished requests by default, not above
  1 (`DEFAULT_UNFINISHED_REQUESTS_WARNING`).

### Fixed

* serwus-test - `Postgres::url` always pointed at `127.0.0.1`, not where testcontainers says
  the container is reached (`get_host`), e.g. from a CI job running in a container.

## 0.2.8 - 2026-11-16

### Breaking

* `actix-web` is a dependency without its `http2` feature: with `default-features = false` the
  server is HTTP/1.1 only. Enable the `http2` feature to keep HTTP/2.

### Added

* `load_env` - reads `.env` into the environment once, without overriding variables already
  set.
* `Serwus::compress` - compresses the responses of the whole service (brotli, gzip, zstd).
* `session` feature - `auth::session`: an opaque session token in an `HttpOnly` cookie, stored
  by the service as a hash (`SessionToken`, `SessionCookie`).
* `auth_aws_lc_rs` feature - `auth` with the `aws-lc-rs` backend of `jsonwebtoken`, without
  `rsa` (RUSTSEC-2023-0071) and `crypto-bigint` 0.5 (RUSTSEC-2026-0387).
* `auth_core` feature - `auth` without a `jsonwebtoken` backend.
* `http2` feature (default) - HTTP/2 in the actix-web server.

### Changed

* `init_pool`, `init_default_pool` and `MultiPoolBuilder::connect` read `.env` first
  (`load_env`).
* `auth` enables `jsonwebtoken/rust_crypto` through the feature list, not the dependency.

### Fixed

* A second `Serwus::start` in one process with the `tracing` feature panicked.
* `openapi_v3` didn't compile without `swagger`; it enables `swagger` now.

## 0.2.7 - 2026-11-09

### Added

* `rabbit_tls` feature - `rabbit` with TLS (rustls) for `amqps://` URIs.
* `utils::read_bytes::read_parts` - reads every part of a `multipart/form-data` payload with
  its field name, file name and content type, within `PartLimits`.
* `utils::read_bytes::Multipart` re-exported from `actix-multipart`.

### Changed

* `rabbit` uses `lapin` instead of `amiquip`, dropping `idna` 0.1.5 (RUSTSEC-2024-0421). TLS
  is now opt-in through `rabbit_tls`.
* `spawn_rabbit_consumer` and `send_and_wait_for_ack` take a `lapin::Channel`.
* `send_and_wait_for_ack` is `async` and returns `SendError::Nack` when the broker refuses the
  message. `SendError` implements `Debug`, `Display` and `Error`.
* `spawn_rabbit_consumer` acknowledges a message only after the actor has handled it, rejects
  invalid JSON without requeueing and cancels itself when the actor stops.

### Fixed

* `JsonError` didn't log 500 Internal Server Error.
* `utils::read_bytes::read_bytes` buffered a whole part in memory before checking
  `max_upload_size`.

## 0.2.6 - 2026-10-26

### Added

* `set_bind_address` to `Serwus` builder.
* `serwus-test` crate.

## 0.2.5 - 2026-09-21

### Added

* `rs256_jwks_native_roots` feature - same as `rs256_jwks`, but the JWKS client trusts
  the operating system certificate store instead of the bundled `webpki-roots` set.

### Changed

* Updated dependencies (dotenv -> dotenvy, jsonwebtoken to 11)
* `rs256_jwks`: `awc` upgraded from `rustls` 0.20 to `rustls` 0.23, now with the
  `webpki-roots` trust anchors. The JWKS client no longer trusts the operating system
  certificate store, so an authority served with a certificate from a private or
  corporate CA will fail TLS validation with an `UnknownIssuer` error. If that affects
  you, enable `rs256_jwks_native_roots` *instead of* `rs256_jwks`:

  ```toml
  serwus = { version = "0.2", features = ["rs256_jwks_native_roots"] }
  ```

  Enabling both keeps `webpki-roots`, because cargo features are additive and `awc`
  checks `webpki-roots` first. Building now also requires a C toolchain, because
  `rustls` 0.23 uses `aws-lc-rs` as its default crypto provider.

## 0.2.4 - 2026-08-10

### Added

* Granular `r2d2` configuration options to `MultiPoolBuilder`
* `MultiPool::state()` which sums numbers from `r2d2::Pool::state()`

### Performance

* Optimize logger by caching environment variables and ANSI configuration using LazyLock

## 0.2.3 - 2026-01-23

### Changed

* Updated dependencies (diesel 2.3, jsonwebtoken to 10)
* JsonError deserializable
* Refactored pipeline

## 0.2.2 - 2025-10-25

### Added

* More `ErrorBuilder` constructors: `not_found`, `bad_request`, `unauthorized`, `forbidden`

### Changed

* Replaced `quick-error` with `thiserror`

## 0.2.1 - 2025-02-04

### Changed

* Tracing feature now prints special handlers in lowered debug log level (/metrics, /_healthcheck, etc.)
* Updated paperclip to 0.9

## 0.2.0 - 2024-04-22

### Added

* Stable rust compatibility (Remove need for `result_flattening`)
* Prometheus metrics via `metrics-rs`
* Mysql support

### Changed

* Add debug info to errors in default error handler
* Use bunyan format for tracing
* Obfuscate passwords in logs

## 0.1.2 - 2024-01-09

### Fixed

* Reinstated rabbit and actix_validation feature to Cargo.toml

## 0.1.1 - 2023-12-21

### Added

* `SanitizedString`
* More docs

## 0.1.0 - 2023-09-26

Initial release

* MultiPool - Master/replica-aware wrapper for r2d2
* StatsPresenter - Framework for readiness and statistics reporting
* JsonError - Middleware that makes actix-web return errors as JSONs

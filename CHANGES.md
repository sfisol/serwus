<!-- markdownlint-configure-file { "no-duplicate-heading": { "siblings_only": true } } -->

<!-- markdownlint-disable-next-line first-line-h1 -->
## Unreleased

### Breaking

* `jsonwebtoken` 12: `encode_jwt` and `FromEncoded::from_encoded` return its `errors::Error`.
  Its RustCrypto backend (`auth`) no longer pulls in `rsa` 0.9 (RUSTSEC-2023-0071),
  `crypto-bigint` 0.5 (RUSTSEC-2026-0387) or `curve25519-dalek` 4 (RUSTSEC-2026-0620).
* An empty secret (`KnowSecret::get_secret`) is not a key: encoding and decoding with it fail
  with `InvalidKeyFormat` instead of signing and verifying tokens with an empty key.

### Added

* `chunked_upload` feature - `utils::chunked_upload`: a file uploaded in parts, each
  a `multipart/form-data` form with the id, offset and total of the file in the `Chunk-Id`,
  `Chunk-Offset` and `Chunk-Total` headers, appended straight to disk (`ChunkedUpload`). A part
  cut off may be sent again, one part of a file is received at a time, a whole file is moved out
  of the way of the parts and removed unless the app moves it where it belongs
  (`Whole::persist`) or keeps it, a file nobody sends more of is removed after a while, and a
  form without the headers of a part is a whole file at once. `ChunkError` answers with
  a `JsonError` whose status tells a client what to do next: send the part again (`408`), go on
  from the byte the server has (`409`, `received` in `data`), send it again in a while (`423`,
  `retry_after` in `data` and `Retry-After`), or that the file is gone (`410`). `default_cors`
  lets the headers of a part through.
* `server::form` - one handler for a form posted by a browser and sent by an app in the page:
  `FormFields` takes the fields as a form or as JSON, by `Content-Type` (documented in swagger
  as a JSON body), and `form_redirect` answers a browser with `303 See Other` (`see_other`), and
  an app asking for JSON with the same address in `FormRedirect`. `encode_location` makes an
  address with letters beyond ASCII fit `Location`.
* `Serwus::unfinished_requests_warning` - the number of unfinished requests above which a
  warning is logged; a service expecting heavy traffic can raise it, e.g. to 1000.
* `Serwus::without_access_log` - no log line for every request, e.g. when a reverse proxy in
  front of the service keeps its own access log.

### Changed

* "Number of unfinished requests" is logged above 100 unfinished requests by default
  (`DEFAULT_UNFINISHED_REQUESTS_WARNING`), not above 1: a few parallel requests, such as
  a page rendered on the server fetching its data, filled the log with it.

### Fixed

* serwus-test - `Postgres::url` points where testcontainers says the container is reached
  (`get_host`), not always at `127.0.0.1`: tests running in a container next to the Docker
  socket, f. ex. a CI job, connect through the gateway of the `bridge` network, and with a TCP
  `DOCKER_HOST` through its host. A local Docker stays at `127.0.0.1`.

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

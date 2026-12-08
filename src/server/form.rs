//! Forms posted by a browser and sent by an app in the page, answered alike.
//!
//! A plain HTML form works without JavaScript: the browser posts it
//! (`application/x-www-form-urlencoded`), and the service redirects back with
//! `303 See Other`, so that a reload doesn't post it again. An app running in the page may send
//! the same fields itself, as JSON with `Accept: application/json`, to show the outcome without
//! loading the page anew. One handler serves both: [`FormFields`] takes the fields either way,
//! and [`form_redirect`] answers the browser with the redirect, and the app with the same
//! address in [`FormRedirect`].
//!
//! ```
//! use actix_web::{HttpRequest, HttpResponse, web};
//! use serde::Deserialize;
//! use serwus::server::form::{FormFields, form_redirect};
//!
//! #[derive(Deserialize)]
//! struct NoteForm {
//!     text: String,
//! }
//!
//! async fn add_note(req: HttpRequest, form: FormFields<NoteForm>) -> HttpResponse {
//!     let NoteForm { text } = form.into_inner();
//!     let location = match text.trim().is_empty() {
//!         true => "/notes/?error=empty",
//!         false => "/notes/?added",
//!     };
//!     form_redirect(&req, location)
//! }
//!
//! let app = actix_web::App::new().route("/notes/add", web::post().to(add_note));
//! ```

use std::ops::{Deref, DerefMut};

use actix_web::{
    FromRequest, HttpMessage, HttpRequest, HttpResponse,
    dev::Payload,
    http::header::{self, CacheControl, CacheDirective},
    mime, web,
};
use futures::future::{FutureExt, LocalBoxFuture, TryFutureExt};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Fields of a form, taken by `Content-Type`: posted by a browser
/// (`application/x-www-form-urlencoded`) as [`web::Form`], sent by an app (anything else) as
/// [`web::Json`]. `FormConfig` and `JsonConfig` apply as they do to those, and fields which
/// can't be taken get the error of the one matching `Content-Type`, f. ex. naming the missing
/// field.
///
/// With the `swagger` feature it's documented as a JSON body, like [`web::Json`]: OpenAPI 2
/// doesn't allow form fields and a body in one operation, and the documentation is read by
/// those who write the app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormFields<T>(pub T);

impl<T> FormFields<T> {
    /// The fields.
    pub fn into_inner(self) -> T {
        self.0
    }
}

impl<T> Deref for FormFields<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> DerefMut for FormFields<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: DeserializeOwned + 'static> FromRequest for FormFields<T> {
    type Error = actix_web::Error;
    type Future = LocalBoxFuture<'static, Result<Self, Self::Error>>;

    fn from_request(req: &HttpRequest, payload: &mut Payload) -> Self::Future {
        let posted = req
            .content_type()
            .eq_ignore_ascii_case(mime::APPLICATION_WWW_FORM_URLENCODED.essence_str());
        if posted {
            web::Form::<T>::from_request(req, payload)
                .map_ok(|web::Form(fields)| Self(fields))
                .boxed_local()
        } else {
            web::Json::<T>::from_request(req, payload)
                .map_ok(|web::Json(fields)| Self(fields))
                .boxed_local()
        }
    }
}

#[cfg(feature = "swagger")]
mod swagger {
    use actix_web::web;
    use paperclip::{
        actix::OperationModifier,
        v2::{
            models::{DefaultOperationRaw, DefaultSchemaRaw},
            schema::Apiv2Schema,
        },
    };

    use super::FormFields;

    impl<T: Apiv2Schema> Apiv2Schema for FormFields<T> {
        fn name() -> Option<String> {
            T::name()
        }

        fn raw_schema() -> DefaultSchemaRaw {
            T::raw_schema()
        }
    }

    impl<T: Apiv2Schema> OperationModifier for FormFields<T> {
        fn update_parameter(op: &mut DefaultOperationRaw) {
            web::Json::<T>::update_parameter(op);
        }
    }
}

/// What an app sending a form gets instead of a redirect: the address a browser would be
/// redirected to. As JSON: `{"location": "/notes/?added"}`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[cfg_attr(feature = "swagger", derive(paperclip::actix::Apiv2Schema))]
pub struct FormRedirect {
    /// The address, as in `Location` of the redirect: through [`encode_location`].
    pub location: String,
}

/// Bytes of an address which `Location` can't carry as they are. `%` isn't among them, so an
/// address already encoded isn't encoded twice.
const LOCATION_ENCODE: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'<').add(b'>').add(b'`');

/// `location` fit for the `Location` header, which takes only ASCII: the rest of the address,
/// f. ex. a path with Polish letters, percent-encoded.
///
/// The address is encoded as a whole, so its structure stays: `?`, `&`, `=`, `+`, `#` pass as
/// they are, and so does `%`, as the start of a byte already encoded. A value put into the
/// address, f. ex. a field of the form, has to be encoded beforehand, or `&` in it starts the
/// next parameter:
///
/// ```
/// use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
/// use serwus::server::form::encode_location;
///
/// let text = utf8_percent_encode("Ala & kot", NON_ALPHANUMERIC);
/// let location = format!("/żółw/?added={text}");
/// assert_eq!(encode_location(&location), "/%C5%BC%C3%B3%C5%82w/?added=Ala%20%26%20kot");
/// ```
pub fn encode_location(location: &str) -> String {
    utf8_percent_encode(location, LOCATION_ENCODE).to_string()
}

/// `303 See Other` to `location` - the browser loads it with `GET`, so a reload doesn't post
/// the form again. Not cached: the same form may lead elsewhere next time.
pub fn see_other(location: &str) -> HttpResponse {
    HttpResponse::SeeOther()
        .insert_header((header::LOCATION, encode_location(location)))
        .insert_header(CacheControl(vec![CacheDirective::NoStore]))
        .finish()
}

/// The answer to a handled form: to a browser [`see_other`], to an app preferring JSON
/// (`Accept: application/json`, parameters such as `charset` aside) `200 OK` with the same
/// address in [`FormRedirect`].
pub fn form_redirect(req: &HttpRequest, location: &str) -> HttpResponse {
    let wants_json = req.get_header::<header::Accept>().is_some_and(|accept| {
        accept.preference().essence_str() == mime::APPLICATION_JSON.essence_str()
    });
    if !wants_json {
        return see_other(location);
    }

    HttpResponse::Ok()
        .insert_header(CacheControl(vec![CacheDirective::NoStore]))
        .json(FormRedirect {
            location: encode_location(location),
        })
}

#[cfg(test)]
mod tests {
    use actix_web::{
        App,
        body::to_bytes,
        http::StatusCode,
        test::{TestRequest, call_and_read_body_json, call_service, init_service, read_body},
    };
    use percent_encoding::NON_ALPHANUMERIC;

    use super::*;

    fn request(accept: Option<&str>) -> HttpRequest {
        let request = TestRequest::post();
        match accept {
            Some(accept) => request.insert_header((header::ACCEPT, accept)),
            None => request,
        }
        .to_http_request()
    }

    fn header_of(response: &HttpResponse, name: header::HeaderName) -> &str {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }

    #[actix_web::test]
    async fn browser_is_redirected() {
        // `Accept` of a form posted by Firefox, and none, f. ex. from curl
        let firefox = "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8";
        for accept in [Some(firefox), None] {
            let response = form_redirect(&request(accept), "/notes/?added#note-5");
            assert_eq!(response.status(), StatusCode::SEE_OTHER, "{accept:?}");
            assert_eq!(
                header_of(&response, header::LOCATION),
                "/notes/?added#note-5"
            );
            assert_eq!(header_of(&response, header::CACHE_CONTROL), "no-store");
        }
    }

    #[actix_web::test]
    async fn app_gets_the_address() {
        for accept in ["application/json", "application/json; charset=utf-8"] {
            let response = form_redirect(&request(Some(accept)), "/notes/?added");
            assert_eq!(response.status(), StatusCode::OK, "{accept}");
            assert_eq!(header_of(&response, header::CACHE_CONTROL), "no-store");

            let body = to_bytes(response.into_body()).await.unwrap();
            let redirect: FormRedirect = serde_json::from_slice(&body).unwrap();
            assert_eq!(redirect.location, "/notes/?added");
        }
    }

    #[actix_web::test]
    async fn address_beyond_ascii_is_encoded() {
        let location = "/żółw/?q=Ala ma kota";
        let encoded = "/%C5%BC%C3%B3%C5%82w/?q=Ala%20ma%20kota";

        let response = form_redirect(&request(None), location);
        assert_eq!(header_of(&response, header::LOCATION), encoded);

        let response = form_redirect(&request(Some("application/json")), location);
        let body = to_bytes(response.into_body()).await.unwrap();
        let redirect: FormRedirect = serde_json::from_slice(&body).unwrap();
        assert_eq!(redirect.location, encoded);
    }

    #[test]
    fn encoded_address_is_not_encoded_twice() {
        let encoded = "/%C5%BC%C3%B3%C5%82w/?q=Ala%20ma%20kota";
        assert_eq!(encode_location(encoded), encoded);
    }

    #[derive(Deserialize)]
    struct NoteForm {
        text: String,
    }

    async fn add_note(req: HttpRequest, form: FormFields<NoteForm>) -> HttpResponse {
        let text = utf8_percent_encode(&form.text, NON_ALPHANUMERIC);
        form_redirect(&req, &format!("/notes/?added={text}"))
    }

    #[actix_web::test]
    async fn fields_come_from_a_form_and_from_json() {
        let app = init_service(App::new().route("/notes", web::post().to(add_note))).await;

        let posted = TestRequest::post()
            .uri("/notes")
            .set_form([("text", "Zażółć & jaźń")])
            .to_request();
        let response = call_service(&app, posted).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            response.headers().get(header::LOCATION).unwrap(),
            "/notes/?added=Za%C5%BC%C3%B3%C5%82%C4%87%20%26%20ja%C5%BA%C5%84"
        );

        let sent = TestRequest::post()
            .uri("/notes")
            .insert_header((header::ACCEPT, "application/json"))
            .set_json(serde_json::json!({ "text": "Ala & kot" }))
            .to_request();
        let redirect: FormRedirect = call_and_read_body_json(&app, sent).await;
        assert_eq!(redirect.location, "/notes/?added=Ala%20%26%20kot");
    }

    #[actix_web::test]
    async fn missing_field_is_named() {
        let app = init_service(App::new().route("/notes", web::post().to(add_note))).await;

        let posted = TestRequest::post()
            .uri("/notes")
            .set_form([("txt", "Ala ma kota")])
            .to_request();
        let sent = TestRequest::post()
            .uri("/notes")
            .insert_header((header::ACCEPT, "application/json"))
            .set_json(serde_json::json!({ "txt": "Ala ma kota" }))
            .to_request();
        for request in [posted, sent] {
            let response = call_service(&app, request).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = read_body(response).await;
            let body = String::from_utf8_lossy(&body);
            assert!(body.contains("missing field `text`"), "{body}");
        }
    }

    #[cfg(feature = "swagger")]
    mod swagger {
        use paperclip::actix::{Apiv2Schema, OpenApiExt, api_v2_operation};

        use super::*;

        #[derive(Deserialize, Apiv2Schema)]
        struct DocumentedNote {
            text: String,
        }

        #[api_v2_operation]
        async fn add_documented_note(
            req: HttpRequest,
            form: FormFields<DocumentedNote>,
        ) -> HttpResponse {
            form_redirect(&req, &format!("/notes/?added={}", form.text.len()))
        }

        #[actix_web::test]
        async fn documented_as_a_json_body() {
            let app = App::new()
                .wrap_api()
                .route(
                    "/notes",
                    paperclip::actix::web::post().to(add_documented_note),
                )
                .with_json_spec_at("/spec")
                .build();
            let app = init_service(app).await;

            let spec: serde_json::Value =
                call_and_read_body_json(&app, TestRequest::get().uri("/spec").to_request()).await;
            let parameters = &spec["paths"]["/notes"]["post"]["parameters"];
            assert_eq!(parameters[0]["in"], "body", "{parameters}");
            assert_eq!(
                parameters[0]["schema"]["$ref"],
                "#/definitions/DocumentedNote"
            );
            assert_eq!(spec["definitions"]["DocumentedNote"]["required"][0], "text");
        }
    }
}

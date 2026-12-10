//! JWT (Json Web Token)

use actix_web::{Error, HttpRequest, error::ErrorUnauthorized};
use jsonwebtoken::{
    DecodingKey, EncodingKey, Header, Validation, decode, encode,
    errors::{Error as JwtError, ErrorKind::ExpiredSignature},
};
use log::warn;
use serde::{Serialize, de::DeserializeOwned};

/// Object implementing this trait is able to provide a secret (for decoding itself)
///
/// An empty secret is not a key: encoding and decoding with it fail with `InvalidKeyFormat`.
pub trait KnowSecret {
    fn get_secret() -> Vec<u8>;
}

// TODO: Unify logic for AccessToken and UserToken
pub fn encode_jwt<T>(object: &T) -> Result<String, JwtError>
where
    T: Serialize + KnowSecret,
{
    let header: &Header = &Header::default();
    encode(header, object, &EncodingKey::from_secret(&T::get_secret())?)
}

/// Trait allowing to be decoded from string to self using some secret.
///
/// Mainly for reading AccessToken from HttpRequest
pub trait FromEncoded: Sized + KnowSecret {
    fn from_encoded(encoded_token: &str) -> Result<Self, JwtError>;
}

impl<T: Clone + DeserializeOwned + KnowSecret> FromEncoded for T {
    fn from_encoded(encoded_token: &str) -> Result<T, JwtError> {
        let header: &Header = &Header::default();
        let validation: &Validation = &Validation::new(header.alg);

        decode::<T>(
            encoded_token,
            &DecodingKey::from_secret(&T::get_secret())?,
            validation,
        )
        .map(|data| data.claims)
    }
}

// TODO: If FromRequest returns Unauthorized, additional headers should be added like WWW-Authorization.
//       See: https://developer.mozilla.org/pl/docs/Web/HTTP/Headers/WWW-Authenticate
pub fn from_request<T: Sized + FromEncoded>(req: &HttpRequest) -> Result<T, Error> {
    let encoded_tokens: Vec<_> = req
        .headers()
        .get_all("Authorization")
        .filter_map(|header_value| header_value.to_str().ok())
        .filter_map(|string_value| {
            let mut split = string_value.split_whitespace();
            if let Some(auth_type) = split.next()
                && auth_type == "Bearer"
            {
                return split.next();
            }
            None
        })
        .collect();

    let encoded_token = match encoded_tokens.len() {
        0 => return Err(ErrorUnauthorized("Missing auth token")),
        1 => encoded_tokens[0],
        _ => return Err(ErrorUnauthorized("Multiple auth headers")),
    };

    match T::from_encoded(encoded_token) {
        Err(error) => {
            if let ExpiredSignature = error.kind() {
                Err(ErrorUnauthorized("Token Expired"))
            } else {
                warn!("Error decoding auth token: {error}");
                Err(ErrorUnauthorized("Invalid Token"))
            }
        }
        Ok(access_token) => Ok(access_token),
    }
}

#[cfg(test)]
mod tests {
    use jsonwebtoken::errors::ErrorKind;
    use serde::Deserialize;

    use super::*;

    #[derive(Clone, Debug, Serialize, Deserialize)]
    struct WithoutSecret {
        exp: i64,
    }

    impl KnowSecret for WithoutSecret {
        fn get_secret() -> Vec<u8> {
            Vec::new()
        }
    }

    // `jsonwebtoken` picks its backend by its features; with both of them the app installs one
    #[cfg(any(
        all(feature = "auth", not(feature = "auth_aws_lc_rs")),
        all(feature = "auth_aws_lc_rs", not(feature = "auth"))
    ))]
    #[test]
    fn a_token_is_decoded_with_the_secret_it_was_encoded_with() {
        #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
        struct Claims {
            sub: String,
            exp: i64,
        }

        impl KnowSecret for Claims {
            fn get_secret() -> Vec<u8> {
                b"secret".to_vec()
            }
        }

        let claims = Claims {
            sub: "someone".to_owned(),
            exp: chrono::Utc::now().timestamp() + 60,
        };

        let token = encode_jwt(&claims).expect("a token");

        assert_eq!(Claims::from_encoded(&token).expect("the claims"), claims);
        assert!(matches!(
            Claims::from_encoded(&format!("{token}x")).map_err(|e| e.into_kind()),
            Err(ErrorKind::InvalidSignature)
        ));
    }

    #[test]
    fn an_empty_secret_is_not_a_key() {
        let encoded = encode_jwt(&WithoutSecret { exp: 0 });
        let decoded = WithoutSecret::from_encoded("e30.e30.e30");

        assert!(matches!(
            encoded.map_err(|e| e.into_kind()),
            Err(ErrorKind::InvalidKeyFormat)
        ));
        assert!(matches!(
            decoded.map_err(|e| e.into_kind()),
            Err(ErrorKind::InvalidKeyFormat)
        ));
    }
}

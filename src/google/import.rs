use super::{Config, Error, http, oauth};
use serde::{Deserialize, Deserializer, de};

const LIMIT: usize = 64 * 1024;

// The externally tagged enum requires exactly one top-level client. Decode
// directly from bytes: a JSON value map would overwrite duplicate keys.
#[derive(Deserialize)]
enum Export {
    #[serde(rename = "installed")]
    Installed(#[serde(deserialize_with = "desktop_object")] Desktop),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Desktop {
    client_id: String,
    client_secret: String,
    #[serde(default, deserialize_with = "present")]
    project_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    auth_uri: Option<String>,
    #[serde(default, deserialize_with = "present")]
    token_uri: Option<String>,
    #[serde(default, deserialize_with = "present")]
    auth_provider_x509_cert_url: Option<String>,
    #[serde(default, deserialize_with = "present")]
    redirect_uris: Option<Vec<String>>,
}

// Optional metadata may be omitted, but explicit null is malformed.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

// A derived struct also accepts a positional array. Require named fields.
fn desktop_object<'de, D: Deserializer<'de>>(d: D) -> Result<Desktop, D::Error> {
    struct Object;
    impl<'de> de::Visitor<'de> for Object {
        type Value = Desktop;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a desktop client object")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<Desktop, A::Error> {
            Desktop::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object)
}

pub(super) fn valid_id(id: &str) -> bool {
    let Some(stem) = id.strip_suffix(".apps.googleusercontent.com") else {
        return false;
    };
    let Some((project, suffix)) = stem.split_once('-') else {
        return false;
    };
    id.len() <= http::MAX_CREDENTIAL
        && !project.is_empty()
        && project.bytes().all(|b| b.is_ascii_digit())
        && !suffix.is_empty()
        && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub(super) fn valid_secret(secret: &str) -> bool {
    !secret.is_empty()
        && secret.len() <= http::MAX_CREDENTIAL
        && secret.bytes().all(|b| b.is_ascii_graphic())
}

impl Desktop {
    fn valid_metadata(&self) -> bool {
        self.project_id
            .as_deref()
            .is_none_or(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_graphic()))
            && self.auth_uri.as_deref().is_none_or(|url| {
                matches!(
                    url,
                    "https://accounts.google.com/o/oauth2/auth" | oauth::AUTHORIZE_URL
                )
            })
            && self.token_uri.as_deref().is_none_or(|url| {
                matches!(
                    url,
                    http::TOKEN_URL | "https://accounts.google.com/o/oauth2/token"
                )
            })
            && self
                .auth_provider_x509_cert_url
                .as_deref()
                .is_none_or(|url| url == "https://www.googleapis.com/oauth2/v1/certs")
            && self.redirect_uris.as_ref().is_none_or(|uris| {
                !uris.is_empty()
                    && uris.iter().collect::<std::collections::BTreeSet<_>>().len() == uris.len()
                    && uris.iter().all(|uri| {
                        matches!(
                            uri.as_str(),
                            "http://localhost"
                                | "http://localhost/"
                                | "http://127.0.0.1"
                                | "http://127.0.0.1/"
                                | "urn:ietf:wg:oauth:2.0:oob"
                        )
                    })
            })
    }
}

/// Parse up to 64 KiB of Google desktop client JSON in memory. Endpoint
/// metadata is checked and discarded. All failures return `Error::Configuration`.
pub fn import_desktop_json(bytes: &[u8]) -> Result<Config, Error> {
    if bytes.len() > LIMIT {
        return Err(Error::Configuration);
    }
    let Export::Installed(client) =
        serde_json::from_slice(bytes).map_err(|_| Error::Configuration)?;
    if !valid_id(&client.client_id)
        || !valid_secret(&client.client_secret)
        || !client.valid_metadata()
    {
        return Err(Error::Configuration);
    }
    Ok(Config::new(client.client_id, Some(client.client_secret)))
}

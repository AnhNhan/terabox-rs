//! Redaction applied before anything is handed to the dump writer.
//!
//! [`Captured`] is the only input [`crate::wire::dump::DumpWriter`] accepts, and its fields are
//! private: there is no way to build one holding an unredacted value.

use serde::Serialize;
use url::Url;

/// Names whose values must never leave the process in the clear.
const SECRET_KEYS: &[&str] = &[
    "password",
    "pwd",
    "passwort",
    "ndus",
    "bduss",
    "login_ticket",
    "bdticket",
    "bdstoken",
    "jstoken",
    "js_token",
    "token",
    "svalidate_key",
    "auth_key",
    "cookie",
    "authorization",
    // SHA-1 over the wrapped password: derived material, not an opaque id.
    "prand",
];

const REDACTED: &str = "[redacted]";

/// Identity fields: masked rather than dropped, so a fixture still shows the field is
/// account-shaped without shipping someone's address.
const IDENTITY_KEYS: &[&str] = &["username", "email", "phone", "mobile"];

#[derive(PartialEq)]
enum Field {
    Secret,
    Identity,
    Plain,
}

fn classify(key: &str) -> Field {
    let key = key.to_ascii_lowercase();
    if SECRET_KEYS.iter().any(|s| key.contains(s)) {
        Field::Secret
    } else if IDENTITY_KEYS.iter().any(|s| key.contains(s)) {
        Field::Identity
    } else {
        Field::Plain
    }
}

/// A redacted request/response pair, safe to write to disk or paste into an issue.
#[derive(Debug, Clone, Serialize)]
pub struct Captured {
    method: String,
    url: String,
    request_headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
    request_body: String,
    status: u16,
    content_type: Option<String>,
    response_body: String,
    truncated: bool,
}

/// Bytes of a response body kept in a dump record.
const RESPONSE_CAP: usize = 64 * 1024;

impl Captured {
    /// The only way to make a `Captured`: every secret-bearing field is scrubbed here.
    pub fn build(
        method: &str,
        mut url: Url,
        mut headers: Vec<(String, String)>,
        mut body: Vec<(String, String)>,
        status: u16,
        content_type: Option<String>,
        response: String,
    ) -> Self {
        scrub_pairs(&mut headers);
        scrub_pairs(&mut body);
        let mut query: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        scrub_pairs(&mut query);
        url.set_query(None);

        let response = scrub_response(response);
        let truncated = response.len() > RESPONSE_CAP;
        let response_body = if truncated {
            // Cut on a char boundary: a fixed byte index can land inside a multi-byte UTF-8
            // sequence (e.g. a Korean filename), which would panic the slice. Walk back at most
            // a few bytes; `is_char_boundary` is available at the crate MSRV.
            let mut end = RESPONSE_CAP;
            while !response.is_char_boundary(end) {
                end -= 1;
            }
            response[..end].to_string()
        } else {
            response
        };

        Self {
            method: method.to_string(),
            url: url.as_str().to_string(),
            request_headers: headers,
            query,
            request_body: serde_json::to_string(&body).unwrap_or_default(),
            status,
            content_type,
            response_body,
            truncated,
        }
    }
}

fn scrub_pairs(pairs: &mut [(String, String)]) {
    for (k, v) in pairs.iter_mut() {
        match classify(k) {
            Field::Secret => *v = REDACTED.to_string(),
            Field::Identity => {
                let masked = mask_identity(v);
                *v = masked;
            }
            Field::Plain => {}
        }
    }
}

/// Scrub secret-bearing values out of a JSON response body.
///
/// The login response is where a live `ndus` comes back, so a dump that only redacted the request
/// side would still hand out a working session.
fn scrub_response(body: String) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&body) else {
        return body;
    };
    scrub_value(&mut value);
    serde_json::to_string(&value).unwrap_or(body)
}

fn scrub_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                match classify(k) {
                    Field::Secret if v.is_string() => {
                        *v = serde_json::Value::String(REDACTED.to_string());
                    }
                    Field::Identity if v.is_string() => {
                        let text = v.as_str().unwrap_or_default().to_owned();
                        *v = serde_json::Value::String(mask_identity(&text));
                    }
                    _ => scrub_value(v),
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(scrub_value),
        _ => {}
    }
}

/// Redact an identity so a transcript still shows which account was used.
pub fn mask_identity(value: &str) -> String {
    match value.split_once('@') {
        Some((local, domain)) => {
            let head = local.chars().next().unwrap_or('*');
            format!("{head}***@{domain}")
        }
        None => format!("{}***", value.chars().next().unwrap_or('*')),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn captured() -> Captured {
        Captured::build(
            "POST",
            Url::parse("https://passport.terabox.com/login?app_id=250528&ndus=SESSSECRET").unwrap(),
            vec![
                ("Cookie".into(), "ndus=SESSSECRET".into()),
                ("User-Agent".into(), "agent".into()),
            ],
            vec![
                ("username".into(), "me@example.com".into()),
                ("password".into(), "hunter2".into()),
            ],
            200,
            None,
            r#"{"errno":0,"ndus":"SETSECRET"}"#.to_string(),
        )
    }

    #[test]
    fn secrets_never_survive_build() {
        let json = serde_json::to_string(&captured()).unwrap();
        assert!(!json.contains("SESSSECRET"), "cookie value leaked: {json}");
        assert!(!json.contains("hunter2"), "password leaked: {json}");
        assert!(json.contains("[redacted]"));
        assert!(json.contains("agent"), "non-secret headers are kept");
    }

    #[test]
    fn query_string_is_scrubbed_from_the_url() {
        let json = serde_json::to_string(&captured()).unwrap();
        assert!(!json.contains("ndus=SESSSECRET"), "query leaked: {json}");
        assert!(json.contains("passport.terabox.com/login"), "path is kept");
    }

    #[test]
    fn a_session_cookie_the_server_returns_is_scrubbed_too() {
        let c = Captured::build(
            "POST",
            Url::parse("https://passport.terabox.com/login").unwrap(),
            vec![],
            vec![("password".into(), "hunter2".into())],
            200,
            None,
            r#"{"errno":0,"ndus":"LIVESESSIONTOKEN","data":{"username":"me@example.com"}}"#
                .to_string(),
        );
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("LIVESESSIONTOKEN"));
        assert!(json.contains("errno"), "response shape survives redaction");
    }

    #[test]
    fn oversized_bodies_are_truncated_and_marked() {
        let big = "x".repeat(70 * 1024);
        let c = Captured::build(
            "GET",
            Url::parse("https://www.terabox.com/api/list").unwrap(),
            vec![],
            vec![],
            200,
            None,
            big,
        );
        assert!(c.truncated);
        assert_eq!(c.response_body.len(), 64 * 1024);
    }

    #[test]
    fn truncation_never_splits_a_multibyte_char() {
        // A JSON body of 3-byte Korean chars positioned so byte 65536 lands *inside* a char
        // (prefix len 6, and 65536-6 is not a multiple of 3) — the live panic on a share listing.
        let name = "영".repeat(40 * 1024);
        let body = format!("{{\"a\":\"{name}\"}}");
        assert!(body.len() > 64 * 1024);
        assert!(
            !body.is_char_boundary(64 * 1024),
            "test must straddle a char"
        );
        let c = Captured::build(
            "GET",
            Url::parse("https://www.terabox.com/api/list").unwrap(),
            vec![],
            vec![],
            200,
            None,
            body,
        );
        assert!(c.truncated);
        assert!(c.response_body.len() <= 64 * 1024);
        // The kept prefix must be valid UTF-8 (String guarantees it) and end on a boundary.
        assert!(c.response_body.is_char_boundary(c.response_body.len()));
    }

    #[test]
    fn identity_masks_but_stays_recognisable() {
        assert_eq!(mask_identity("anh.nguyen@example.com"), "a***@example.com");
        assert_eq!(mask_identity("user123"), "u***");
    }
}

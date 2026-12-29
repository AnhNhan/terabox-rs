//! Credential login against the passport chain, and the session that comes out of it.
//!
//! chain: bootstrap page (tokens + `browserid`) -> `getpubkey` (AES-unwrapped RSA key) ->
//! `prelogin` (challenge fields) -> `login` (wrapped password + `prand`).
//!
//! The final `login` post is guarded by the anti-bot drag challenge (`errno 460030`,
//! `errmsg:"dragdrop"` — live-confirmed): [`crate::captcha`] solves it headlessly, bound to the
//! refusal's `request_id_string`, and the identical login is replayed once with the earned
//! `captcha_ticket`. A login that still fails after that replay is a real refusal.

pub mod challenge;

use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use url::Url;

use crate::config::Paths;
use crate::error::{Result, TeraBoxError};
use crate::secrets::{SecretStore, StoredSession};
use crate::wire::WireClient;
use crate::wire::crypto;
use crate::wire::endpoints::SESSION_COOKIE;
use challenge::{ChallengeKind, ChallengeStore, PendingChallenge};

pub enum LoginStep {
    Authenticated(StoredSession),
    NeedsCode { expires_at: i64 },
    NeedsCaptcha { image: Vec<u8>, saved_to: String },
}

impl std::fmt::Debug for LoginStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Authenticated(s) => write!(f, "Authenticated({})", s.email),
            Self::NeedsCode { expires_at } => f
                .debug_struct("NeedsCode")
                .field("expires_at", expires_at)
                .finish(),
            Self::NeedsCaptcha { saved_to, .. } => f
                .debug_struct("NeedsCaptcha")
                .field("saved_to", saved_to)
                .finish(),
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or_default()
}

pub struct Session {
    wire: WireClient,
    paths: Paths,
    challenges: ChallengeStore,
}

impl Session {
    pub fn new(wire: WireClient, paths: Paths) -> Self {
        Self {
            wire,
            challenges: ChallengeStore::new(paths.clone()),
            paths,
        }
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }
    pub fn wire(&self) -> &WireClient {
        &self.wire
    }

    /// Fetch the login page and pull `pcftoken` plus the `jstoken2` query params out of its
    /// `templateData` script.
    async fn bootstrap(&self) -> Result<BootstrapTokens> {
        let html = self
            .wire
            .get_text(self.wire.endpoints.bootstrap(), &[])
            .await?;
        let data = template_data(&html).ok_or_else(|| {
            TeraBoxError::Internal("login page had no parseable templateData".to_string())
        })?;
        bootstrap_tokens(&data)
    }

    /// RSA public key, AES-unwrapped from `getpubkey`'s `pp1`/`pp2`.
    async fn public_key(&self) -> Result<String> {
        let value = self
            .wire
            .get_json(self.wire.endpoints.getpubkey(), &[])
            .await?;
        let data = value.get("data").unwrap_or(&value);
        let pp1 =
            field(data, "pp1").ok_or_else(|| TeraBoxError::Internal("getpubkey: no pp1".into()))?;
        let pp2 =
            field(data, "pp2").ok_or_else(|| TeraBoxError::Internal("getpubkey: no pp2".into()))?;
        crypto::decrypt_pp(&pp1, &pp2)
    }

    /// Returns the challenge fields the login call must echo back.
    async fn prelogin(&self, email: &str, bootstrap: &BootstrapTokens) -> Result<Value> {
        let url = with_query(self.wire.endpoints.prelogin(), &bootstrap.jstoken2_query);
        let value = self
            .wire
            .post_form(
                url,
                vec![
                    ("client", "web".to_string()),
                    ("pass_version", "2.8".to_string()),
                    ("clientfrom", "h5".to_string()),
                    ("pcftoken", bootstrap.pcftoken.clone()),
                    ("email", email.to_string()),
                ],
            )
            .await?;
        Ok(value.get("data").cloned().unwrap_or(value))
    }

    /// Sign in. Every parameter the server handed out gets echoed back on the login form.
    pub async fn login(&self, email: &str, password: &str) -> Result<LoginStep> {
        let bootstrap = self.bootstrap().await?;
        let pubkey = self.public_key().await?;
        let prelogin = self.prelogin(email, &bootstrap).await?;
        // A failed prelogin carries no challenge fields, and a login built from empty ones is
        // rejected for reasons that have nothing to do with the password. Stop here instead.
        if field(&prelogin, "seval")
            .filter(|v| !v.is_empty())
            .is_none()
        {
            return Err(TeraBoxError::Server {
                errno: value_code(&prelogin).unwrap_or(-1),
                message: format!(
                    "prelogin returned no seval (pcftoken {} chars)",
                    bootstrap.pcftoken.len()
                ),
            });
        }

        if let Some(step) = self.challenged(&prelogin, email).await? {
            return Ok(step);
        }

        let encpwd = crypto::encrypt_password(password, &pubkey)?;
        let seval = field(&prelogin, "seval").unwrap_or_default();
        let random = field(&prelogin, "random").unwrap_or_default();
        let timestamp = field(&prelogin, "timestamp").unwrap_or_default();
        let browserid = self.wire.cookie("browserid").unwrap_or_default();
        let prand = crypto::prand(&seval, &encpwd, email, &browserid, &random);

        // Built once, posted twice: the anti-bot gate below replays the *identical* login after
        // clearing the challenge, so the credential wrapping is not recomputed (and the server
        // sees the same prand it already accepted the parameters for).
        let form: Vec<(&'static str, String)> = vec![
            ("client", "web".to_string()),
            ("pass_version", "2.8".to_string()),
            ("clientfrom", "h5".to_string()),
            ("pcftoken", bootstrap.pcftoken),
            ("prand", prand),
            ("email", email.to_string()),
            ("pwd", encpwd),
            ("seval", seval),
            ("random", random),
            ("timestamp", timestamp),
        ];
        let login_url = with_query(self.wire.endpoints.login(), &bootstrap.jstoken2_query);
        let mut value = self.wire.post_form(login_url.clone(), form.clone()).await?;

        // The passport guards the credential POST with the same anti-bot drag challenge that
        // guards share writes: `errno 460030`, `errmsg:"dragdrop"`, and a `request_id` to bind
        // the answer to. Solve it headlessly (ticket lands in the shared jar) and replay the
        // login once — exactly the desktop app's queue-and-replay, minus the browser.
        if let Some(logid) = dragdrop_gate(&value) {
            tracing::info!("login challenged by an anti-bot puzzle; solving it");
            crate::captcha::unlock(&self.wire, logid.as_deref()).await?;
            value = self.wire.post_form(login_url, form).await?;
        }

        if let Some(step) = self.challenged(&value, email).await? {
            return Ok(step);
        }
        if !succeeded(&value) {
            // The server's own verdict, mapped by its errno and message — never an invented
            // `WrongPassword` for a response that did not say the password was wrong.
            return Err(TeraBoxError::Server {
                errno: value_code(&value).unwrap_or(-1),
                message: field(&value, "errmsg")
                    .or_else(|| field(&value, "msg"))
                    .unwrap_or_else(|| value.to_string()),
            });
        }
        Ok(LoginStep::Authenticated(self.session_for(email)?))
    }

    /// A session from the jar. `ndus` only ever arrives as a cookie, never in the JSON body.
    fn session_for(&self, email: &str) -> Result<StoredSession> {
        let ndus = self.wire.cookie(SESSION_COOKIE).ok_or_else(|| {
            TeraBoxError::Internal("login succeeded without a session cookie".to_string())
        })?;
        self.challenges.clear(email);
        let mut cookies = std::collections::BTreeMap::new();
        cookies.insert(SESSION_COOKIE.to_string(), ndus);
        Ok(StoredSession {
            email: email.to_string(),
            cookies,
            saved_at: now(),
        })
    }

    /// Does this response demand a challenge, or is the account already usable? The field names are
    /// unconfirmed: no probe account triggered one, so detection reads the candidate field
    /// names.
    async fn challenged(&self, value: &Value, email: &str) -> Result<Option<LoginStep>> {
        let kind = if present(value, &["captcha", "vcode_digest"]) {
            Some(ChallengeKind::Captcha)
        } else if present(value, &["need_verify", "vcode", "email_verify"]) {
            Some(ChallengeKind::Code)
        } else {
            None
        };
        let Some(kind) = kind else { return Ok(None) };

        let expires_at = now() + 15 * 60;
        self.challenges.save(&PendingChallenge {
            email: email.to_string(),
            kind,
            expires_at,
        })?;
        match kind {
            ChallengeKind::Code => Ok(Some(LoginStep::NeedsCode { expires_at })),
            ChallengeKind::Captcha => {
                let url = field(value, "captcha_url")
                    .or_else(|| field(value, "image"))
                    .and_then(|raw| Url::parse(&raw).ok())
                    .ok_or(TeraBoxError::ChallengeUnresolvable)?;
                let image = self.wire.get_bytes(url, &[]).await?;
                let saved = self.paths.state_dir.join("captcha.png");
                std::fs::write(&saved, &image).map_err(|e| TeraBoxError::Storage(e.to_string()))?;
                Ok(Some(LoginStep::NeedsCaptcha {
                    image,
                    saved_to: saved.display().to_string(),
                }))
            }
        }
    }

    /// No challenge answer path exists yet: no probe run triggered one, so the verify and captcha
    /// endpoints are unconfirmed. The record survives, and the failure is named rather than guessed.
    fn unanswered(&self, email: &str) -> Result<LoginStep> {
        if let Ok(Some(pending)) = self.challenges.take(email, now()) {
            let _ = self.challenges.save(&pending);
        }
        Err(TeraBoxError::ChallengeUnresolvable)
    }

    pub async fn submit_code(&self, email: &str, _code: &str) -> Result<LoginStep> {
        self.unanswered(email)
    }

    pub async fn answer_captcha(
        &self,
        email: &str,
        _password: &str,
        _answer: &str,
    ) -> Result<LoginStep> {
        self.unanswered(email)
    }

    pub fn store(&self, email: &str) -> SecretStore {
        SecretStore::open(&self.paths, email)
    }
    pub fn pending(&self, email: &str) -> Result<Option<PendingChallenge>> {
        self.challenges.take(email, now())
    }
}

/// Tokens lifted from the login page's `templateData` script.
struct BootstrapTokens {
    pcftoken: String,
    /// Query params expected by `/passport/prelogin` and `/passport/login`:
    /// `jstoken2` -> `jstoken2`, `jcn` -> `_jtn`, `rtm` -> `_rtm`.
    jstoken2_query: Vec<(&'static str, String)>,
}

fn bootstrap_tokens(data: &Value) -> Result<BootstrapTokens> {
    const JSTOKEN2_PARAM_MAP: [(&str, &str); 3] =
        [("jstoken2", "jstoken2"), ("jcn", "_jtn"), ("rtm", "_rtm")];

    let pcftoken = data
        .get("pcftoken")
        .and_then(|v| v.as_str())
        .filter(|token| !token.is_empty())
        .map(str::to_string)
        .ok_or_else(|| TeraBoxError::Internal("templateData carried no pcftoken".to_string()))?;

    let mut jstoken2_query = Vec::new();
    for (src_key, query_key) in JSTOKEN2_PARAM_MAP {
        if let Some(value) = field(data, src_key).filter(|v| !v.is_empty()) {
            jstoken2_query.push((query_key, value));
        }
    }

    Ok(BootstrapTokens {
        pcftoken,
        jstoken2_query,
    })
}

fn with_query(mut url: Url, params: &[(&str, String)]) -> Url {
    if !params.is_empty() {
        let mut pairs = url.query_pairs_mut();
        for (key, value) in params {
            pairs.append_pair(key, value);
        }
    }
    url
}

/// Extract the `templateData` object from the login page.
///
/// The page arrives as one very long line, so "first `{` to last `}`" runs off the end of the object
/// into unrelated scripts and never parses. The object is found by matching braces, ignoring braces
/// inside strings.
fn template_data(html: &str) -> Option<Value> {
    let start = html.find("var templateData")?;
    let open = html[start..].find('{')? + start;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (offset, byte) in html.as_bytes()[open..].iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        match byte {
            b'\\' if in_string => escaped = true,
            b'"' => in_string = !in_string,
            b'{' if !in_string => depth += 1,
            b'}' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return serde_json::from_str(&html[open..open + offset + 1]).ok();
                }
            }
            _ => {}
        }
    }
    None
}

fn field(value: &Value, name: &str) -> Option<String> {
    let raw = value.get(name)?;
    match raw {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Number(n) => Some(n.to_string()),
        other => Some(other.to_string()),
    }
}

fn present(value: &Value, names: &[&str]) -> bool {
    names.iter().any(|name| match value.get(*name) {
        Some(Value::Null) | None => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(other) => !other.is_null(),
    })
}

/// The errno the passport raises when it wants an anti-bot challenge cleared before it will
/// finish a login. Live-confirmed: `passport/login` answers `{"errmsg":"dragdrop","errno":460030,
/// "request_id_string":"…"}`. The `errmsg` names the challenge type; only `dragdrop` is solvable
/// today (see [`crate::captcha`]). Returns the relay logid to bind the answer to when `value` is
/// such a gate, so the caller can solve-and-replay.
fn dragdrop_gate(value: &Value) -> Option<Option<String>> {
    const ERRNO_ANTI_BOT: i64 = 460030;
    (value_code(value) == Some(ERRNO_ANTI_BOT)).then(|| crate::captcha::relay_logid(value))
}

fn value_code(value: &Value) -> Option<i64> {
    value
        .get("code")
        .or_else(|| value.get("errno"))
        .and_then(|v| v.as_i64())
}

/// Passport answers with `code`, the web API with `errno`. Accept both.
fn succeeded(value: &Value) -> bool {
    matches!(
        value
            .get("code")
            .or_else(|| value.get("errno"))
            .and_then(|v| v.as_i64()),
        Some(0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_jstoken2_query_params_from_template_data() {
        let data = serde_json::json!({
            "pcftoken": "abc123",
            "jstoken2": "tok+/=",
            "jcn": 1,
            "rtm": 1798507871
        });
        let tokens = bootstrap_tokens(&data).unwrap();
        assert_eq!(tokens.pcftoken, "abc123");
        assert_eq!(
            tokens.jstoken2_query,
            vec![
                ("jstoken2", "tok+/=".to_string()),
                ("_jtn", "1".to_string()),
                ("_rtm", "1798507871".to_string()),
            ]
        );
        let url = with_query(
            Url::parse("https://www.terabox.com/passport/login").unwrap(),
            &tokens.jstoken2_query,
        );
        assert_eq!(
            url.as_str(),
            "https://www.terabox.com/passport/login?jstoken2=tok%2B%2F%3D&_jtn=1&_rtm=1798507871"
        );
    }

    #[test]
    fn omits_missing_or_empty_jstoken2_params() {
        let data = serde_json::json!({
            "pcftoken": "abc123",
            "jstoken2": "",
            "jcn": null
        });
        let tokens = bootstrap_tokens(&data).unwrap();
        assert!(tokens.jstoken2_query.is_empty());
        let url = with_query(
            Url::parse("https://www.terabox.com/passport/prelogin").unwrap(),
            &tokens.jstoken2_query,
        );
        assert_eq!(url.as_str(), "https://www.terabox.com/passport/prelogin");
    }
}

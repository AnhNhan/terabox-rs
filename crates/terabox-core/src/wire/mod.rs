//! The HTTP boundary: one client, one cookie jar, and the only place an exchange is captured.

pub mod crypto;
pub mod dump;
pub mod endpoints;
pub mod redact;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use url::Url;

use dump::DumpWriter;
use endpoints::{Endpoints, user_agent};
use redact::Captured;

use crate::error::{Result, TeraBoxError};

pub use endpoints::{BROWSER_ID_COOKIE, SESSION_COOKIE};

/// The client's own cookie jar.
///
/// reqwest's store is deliberately off: the login chain has to read specific cookies back out
/// (`browserid` feeds the `prand` digest, `ndus` *is* the session) and the host can move mid-flow,
/// which an opaque jar cannot expose.
#[derive(Debug, Default, Clone)]
pub struct CookieJar(BTreeMap<String, String>);

impl CookieJar {
    fn absorb(&mut self, response: &reqwest::Response) {
        for value in response.headers().get_all("set-cookie") {
            let Ok(text) = value.to_str() else { continue };
            if let Some((name, cookie_value)) =
                text.split(';').next().and_then(|pair| pair.split_once('='))
            {
                let name = name.trim();
                if !name.is_empty() {
                    self.0
                        .insert(name.to_string(), cookie_value.trim().to_string());
                }
            }
        }
    }

    fn put(&mut self, name: &str, value: &str) {
        self.0.insert(name.to_string(), value.to_string());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    fn header(&self) -> Option<String> {
        if self.0.is_empty() {
            return None;
        }
        Some(
            self.0
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}

pub struct WireClient {
    http: reqwest::Client,
    pub endpoints: Endpoints,
    jar: Arc<Mutex<CookieJar>>,
    dump: Option<Arc<tokio::sync::Mutex<DumpWriter>>>,
    throttle: Arc<Mutex<Throttle>>,
    /// The schedule [`RATE_LIMIT_WAITS`] spells, held so a test can ask for a faster one. Production
    /// builds never change it.
    rate_limit_waits: &'static [Duration],
}

/// What this run's traffic has earned from the server's frequency control.
///
/// It lives on the client, not on a call, because the refusal is a fact about the *account*: the
/// burst that caused it is over, but the window it was measured in is not, so a paginated walk that
/// keeps firing at full speed is earning the next refusal. The faces drain
/// [`WireClient::take_wait_sentences`]
/// instead of inventing their own wording for a wait they did not perform.
#[derive(Debug, Default)]
pub struct Throttle {
    /// How many requests this run has been refused for frequency reasons — the figure the page pace
    /// grows on, and the only thing a walk can know about its own reception.
    refusals: usize,
    /// One sentence per wait that happened, in the order they happened.
    sentences: Vec<String>,
}

impl Throttle {
    /// Record a wait about to be spent, and say so once, in the words every face will print.
    ///
    /// The refusal is counted once, on its first wait: three waits are one refusal, and a pace that
    /// doubled per *wait* would slow a walk eightfold for a single "not now".
    fn waited(&mut self, endpoint: &str, errno: i64, wait: Duration, attempt: usize, total: usize) {
        if attempt == 1 {
            self.refusals += 1;
        }
        self.sentences.push(format!(
            "{endpoint} rate-limited (errno {errno}): waited {}s (retry {attempt} of {total})",
            wait.as_secs(),
        ));
    }
}

/// How long a connection attempt may take before the endpoint counts as unreachable. The CDN
/// edges do go sick — one was observed refusing to complete handshakes for an hour while its
/// siblings served fine — and reqwest's default is to wait forever, which turns a dead edge
/// into a hung transfer instead of a retryable failure.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Whole-request bound for the small JSON/HTML calls. Downloads are exempt: a multi-gigabyte
/// body must not be killed for taking an hour, so their liveness is watched per chunk instead
/// (see [`Download::chunk`]).
pub(crate) const API_TIMEOUT: Duration = Duration::from_secs(30);

/// Longest a download body may stay silent between chunks. Even a heavily throttled edge
/// trickles bytes continuously; a minute of absolute silence means the connection is stuck
/// open — dead but never closed — and only interrupting it lets the puller re-mint the link
/// and resume from its `.part`.
pub(crate) const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Floor of an upload request's whole-body bound. The rest is proportional to the bytes being
/// sent; see [`upload_timeout`].
pub(crate) const UPLOAD_TIMEOUT_FLOOR: Duration = Duration::from_secs(30);

/// The send rate a block's deadline is priced at: 32 KiB/s. Free sessions are throttled from the
/// server side, so a legitimate block can take minutes on a healthy connection that is merely slow.
/// A bound tuned to a fast line would kill uploads that were making progress, and a request killed
/// for being slow is worse than one left alone: it arrives as our own timeout but reads as a server
/// refusal.
pub(crate) const UPLOAD_SLOW_RATE: u64 = 32 * 1024;

/// The freq-control codes: refusals to serve *now*, not refusals of the request.
///
/// `31034` is the one observed live, earned by a burst of `api/search` pages. The table is a slice
/// because the codes are the lineage's, not ours: a second spelling would turn up the same way, and
/// a walk must not have to be re-tuned to notice it.
pub const FREQ_CONTROL: &[i64] = &[31034];

/// How long to wait before re-asking a request freq control refused: 1 s, then 2 s, then 4 s.
///
/// Seven seconds of patience per request, then the caller is told the account is throttled rather
/// than left waiting on a run that has stopped being useful. The first figure is also the pace a
/// paginated walk keeps after a refusal (see [`WireClient::page_pace`]): a 30-page search fired at
/// full speed is exactly the burst that earns `errno 31034`, observed live.
///
/// The figures are the client's own: the refusal carries no `Retry-After`, so the waits are not a
/// guess about the server's window — they only have to be long enough that a burst-induced throttle
/// has passed. A window measured at about a minute is *not* outlasted by them, and that is
/// deliberate: patience bought per request would spend it on asks that were never going to be
/// answered, so the measured figure lives in the hint instead (`error::RATE_LIMIT_HINT`).
pub const RATE_LIMIT_WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// How often the page pace doubles on a refusal before it stops growing: 1 s, 2 s, 4 s, 8 s.
///
/// Capped because the doubling answers "this run keeps being refused", which has two readings — the
/// window is tighter than a second, or the account is closed for a minute and nothing one command
/// does will help. Growing past 8 s only makes the second reading cost more.
pub const PACE_ESCALATION_STEPS: usize = 3;

/// How long a request carrying `bytes` of file content may take.
///
/// Scaled by size rather than fixed, because a ceiling that is right for a 4 MiB block is either
/// fatal for a 60 MiB one or useless for a small one. A connection wedged mid-body is still caught —
/// it costs the time its own size allows.
pub(crate) fn upload_timeout(bytes: u64) -> Duration {
    UPLOAD_TIMEOUT_FLOOR + Duration::from_secs(bytes.div_ceil(UPLOAD_SLOW_RATE).max(1))
}

impl WireClient {
    /// Build the client. `dump_path` turns on the sanitized wire dump used to make fixtures.
    pub async fn new(endpoints: Endpoints, dump_path: Option<&std::path::Path>) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(user_agent())
            .gzip(true)
            .connect_timeout(CONNECT_TIMEOUT)
            .build()?;
        let dump = match dump_path {
            Some(path) => Some(Arc::new(tokio::sync::Mutex::new(
                DumpWriter::open(path).await?,
            ))),
            None => None,
        };
        Ok(Self {
            http,
            endpoints,
            jar: Arc::new(Mutex::new(CookieJar::default())),
            dump,
            throttle: Arc::new(Mutex::new(Throttle::default())),
            rate_limit_waits: &RATE_LIMIT_WAITS,
        })
    }

    /// Replace the rate-limit wait schedule. A test seam and nothing more: the production schedule
    /// is [`RATE_LIMIT_WAITS`], and waiting seven real seconds per refused request would make the
    /// suite depend on a clock.
    #[must_use]
    pub fn with_rate_limit_waits(mut self, waits: &'static [Duration]) -> Self {
        self.rate_limit_waits = waits;
        self
    }

    /// How many requests this run has been refused for frequency reasons. The honest answer to
    /// "did the server like this run", and the figure [`Self::page_pace`] grows on.
    pub fn refusals(&self) -> usize {
        self.throttle.lock().expect("throttle").refusals
    }

    /// How far apart a paginated walk spaces its requests.
    ///
    /// One second by default, and unconditionally: the burst this prevents is one a run cannot see
    /// coming — a whole-drive folders-only search asks its 30 pages as fast as the network allows,
    /// closes the account's freq-control window, and is then refused *by the next command*, on its
    /// very first page, where reacting is too late to help.
    ///
    /// The figure is the same one the client waits out a refusal with, doubled per refusal this run
    /// has been given up to [`PACE_ESCALATION_STEPS`]: one answer to "how long to wait before
    /// re-asking" and "how fast to go on asking", because a walk that paced itself faster than its
    /// own retry would be claiming a speed the server has just refused.
    pub fn page_pace(&self) -> Duration {
        let Some(base) = self.rate_limit_waits.first().copied() else {
            return Duration::ZERO;
        };
        let steps = self.refusals().min(PACE_ESCALATION_STEPS);
        base.saturating_mul(1 << steps)
    }

    /// Take the sentences describing the waits this run has already spent, leaving none behind.
    ///
    /// Core composes them once, at the wait; a face that prints them is reporting a thing that
    /// happened, not describing a policy it guessed at.
    pub fn take_wait_sentences(&self) -> Vec<String> {
        std::mem::take(&mut self.throttle.lock().expect("throttle").sentences)
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        self.jar.lock().expect("jar").get(name).map(str::to_string)
    }

    /// Rehydrate a persisted session into the live jar, merging onto whatever cookies are already
    /// held (used when a share unlock cookie must survive into the authenticated half).
    pub fn seed(&self, cookies: &std::collections::BTreeMap<String, String>) {
        let mut jar = self.jar.lock().expect("jar");
        for (name, value) in cookies {
            jar.put(name, value);
        }
    }

    /// Replace all cookies in the jar with `cookies`. Used when loading or switching an account
    /// session so cookies from a previous account or share never bleed across requests.
    pub fn replace_cookies(&self, cookies: &std::collections::BTreeMap<String, String>) {
        let mut jar = self.jar.lock().expect("jar");
        jar.0.clear();
        for (name, value) in cookies {
            jar.put(name, value);
        }
    }

    /// Clear all cookies from the jar.
    pub fn clear_cookies(&self) {
        self.jar.lock().expect("jar").0.clear();
    }

    async fn record(&self, captured: Captured) {
        if let Some(writer) = &self.dump {
            let mut writer = writer.lock().await;
            if let Err(e) = writer.record(&captured).await {
                tracing::warn!(%e, "wire dump failed");
            }
        }
    }
}

impl WireClient {
    fn referer(&self) -> String {
        self.endpoints.host.origin().ascii_serialization()
    }

    /// Headers the client actually sends, so a dump can reproduce the request. Values are scrubbed
    /// by `Captured::build`.
    fn sent_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("User-Agent".to_string(), user_agent().to_string()),
            ("Referer".to_string(), self.referer()),
        ];
        if let Some(cookie) = self.jar.lock().expect("jar").header() {
            headers.push(("Cookie".to_string(), cookie));
        }
        headers
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        method: &str,
        url: Url,
        form: Vec<(String, String)>,
    ) -> Result<(u16, Option<String>, String)> {
        let headers = self.sent_headers();
        // The same headers that get recorded are the ones actually sent: a transcript that described
        // a request the client did not make would be useless for diagnosing drift.
        let mut request = request.header("Referer", self.referer());
        if let Some(cookie) = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("cookie"))
            .map(|(_, value)| value.clone())
        {
            request = request.header("Cookie", cookie);
        }
        let response = request.send().await?;
        let status = response.status().as_u16();
        self.jar.lock().expect("jar").absorb(&response);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        // A body the transport cannot deliver is a failure of the request, not an empty answer.
        // Reading it as `""` here is what produced `http 200:` — a success status presented as a
        // diagnosis — every time a connection died mid-body or a gzip stream broke, and the puller
        // could not retry it because a 200 is by definition not a refusal. The transcript still
        // records the call, with the body it was able to capture.
        let read = response.text().await;
        let captured = match &read {
            Ok(body) => body.clone(),
            Err(_) => String::new(),
        };
        self.record(Captured::build(
            method,
            url,
            headers,
            form,
            status,
            content_type.clone(),
            captured,
        ))
        .await;
        Ok((status, content_type, read?))
    }
}

impl WireClient {
    /// Whether a sanitized wire transcript is being written for this run.
    ///
    /// A caller can ask this without knowing what a transcript is for: it is the condition under
    /// which a diagnosis may name the client's own intake as a suspect, because that is the one
    /// place the user can go on to check the claim.
    pub fn dumping(&self) -> bool {
        self.dump.is_some()
    }

    /// GET a JSON document, waiting out a freq-control refusal before reporting one.
    ///
    /// The patience lives here rather than in the callers because the refusal is not about the
    /// request: `api/search` answers `errno 31034` to the fourth page of a walk exactly as it answers
    /// it to a quota check, and every read would otherwise re-implement — or, as they did, not
    /// implement — the same wait. Only the `200`-with-an-`errno` shape is re-asked, because that is
    /// what the service actually does with it; a refusal that arrives on an error status is mapped to
    /// the same kind, but a status we did not observe is not a reason to hammer the endpoint.
    /// Each attempt is its own line in the wire dump, so a `--wire-dump` of a throttled run shows
    /// the waits rather than just the last refusal.
    pub async fn get_json(
        &self,
        url: Url,
        query: &[(&'static str, String)],
    ) -> Result<serde_json::Value> {
        let endpoint = endpoint_label(&url);
        let url = with_query(url, query);
        let total = self.rate_limit_waits.len();
        let mut remaining = self.rate_limit_waits.iter();
        let mut waited = Duration::ZERO;
        let mut attempts = 0usize;
        loop {
            let request = self.http.get(url.clone()).timeout(API_TIMEOUT);
            let (status, _, body) = self.send(request, "GET", url.clone(), vec![]).await?;
            let value = json_body(&endpoint, status, &body)?;
            let Some(errno) = freq_control(&value) else {
                return Ok(value);
            };
            let Some(wait) = remaining.next() else {
                return Err(rate_limited(endpoint, errno, waited));
            };
            attempts += 1;
            waited += *wait;
            self.throttle
                .lock()
                .expect("throttle")
                .waited(&endpoint, errno, *wait, attempts, total);
            tokio::time::sleep(*wait).await;
        }
    }

    /// GET raw text: the bootstrap HTML page whose script carries the login tokens.
    pub async fn get_text(&self, url: Url, query: &[(&'static str, String)]) -> Result<String> {
        let url = with_query(url, query);
        let request = self.http.get(url.clone()).timeout(API_TIMEOUT);
        let (status, _, body) = self.send(request, "GET", url, vec![]).await?;
        if (200..300).contains(&status) {
            Ok(body)
        } else {
            Err(http_status(status, &body))
        }
    }

    /// POST an urlencoded form. Passport endpoints take their parameters in the body, not the query.
    ///
    /// No retry, unlike [`Self::get_json`]: a POST is a write, and re-sending one that was refused
    /// for frequency reasons would duplicate the action if the refusal only ever reached the client.
    /// The mapping is still the central one, so a throttled write names itself as a throttle.
    pub async fn post_form(
        &self,
        url: Url,
        form: Vec<(&str, String)>,
    ) -> Result<serde_json::Value> {
        let form: Vec<(String, String)> =
            form.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let recorded = form.clone();
        let endpoint = endpoint_label(&url);
        let request = self.http.post(url.clone()).form(&form).timeout(API_TIMEOUT);
        let (status, _, body) = self.send(request, "POST", url, recorded).await?;
        json_body(&endpoint, status, &body)
    }

    /// POST a raw pre-formatted body with extra headers (the opaque `<context>` body with
    /// `X-Download-From: baiduyun` to `api/sharedownload`).
    pub async fn post_raw_body(
        &self,
        url: Url,
        body: String,
        headers: &[(&str, &str)],
    ) -> Result<serde_json::Value> {
        let recorded = vec![("body".to_string(), body.clone())];
        let endpoint = endpoint_label(&url);
        let mut request = self.http.post(url.clone()).body(body).timeout(API_TIMEOUT);
        for &(k, v) in headers {
            request = request.header(k, v);
        }
        let (status, _, resp_body) = self.send(request, "POST", url, recorded).await?;
        json_body(&endpoint, status, &resp_body)
    }

    /// POST a multipart body whose payload is file bytes, and read the JSON answer.
    ///
    /// Not [`API_TIMEOUT`]: that budget belongs to small JSON calls, and a block of file bytes on a
    /// throttled session legitimately takes minutes. The bound scales with the payload instead; see
    /// [`upload_timeout`].
    ///
    /// The dump records each part's field name, filename and byte length, never its bytes. The file
    /// is the user's own, and a transcript of a 10 GB upload would be a 10 GB log; the request shape
    /// and the answer are what a fixture needs, and both are recorded.
    pub async fn post_multipart(
        &self,
        url: Url,
        query: &[(&'static str, String)],
        parts: Vec<Part>,
    ) -> Result<serde_json::Value> {
        let url = with_query(url, query);
        let endpoint = endpoint_label(&url);
        let mut form = reqwest::multipart::Form::new();
        let mut recorded = Vec::new();
        let mut payload = 0u64;
        for part in parts {
            let len = part.bytes.len() as u64;
            payload += len;
            recorded.push((
                part.field.to_string(),
                format!("{len} bytes as {}", part.filename),
            ));
            form = form.part(
                part.field,
                reqwest::multipart::Part::bytes(part.bytes).file_name(part.filename),
            );
        }
        let request = self
            .http
            .post(url.clone())
            .multipart(form)
            .timeout(upload_timeout(payload));
        let (status, _, body) = self.send(request, "POST", url, recorded).await?;
        json_body(&endpoint, status, &body)
    }

    /// GET a file's bytes, handing them over chunk by chunk instead of buffering them: the stated
    /// RSS bound forbids holding a multi-gigabyte transfer in memory. The signed download URL is only
    /// accepted with the same UA, cookie, and referer the API calls carry, so this goes out through
    /// the session client rather than a bare one. Not dumped — same rule as `get_bytes` — because the
    /// body is the file; the JSON that produced the link *is* dumped, and that is the transcript a
    /// fixture needs.
    pub async fn download(&self, url: &str, from: u64) -> Result<Download> {
        let parsed = Url::parse(url)
            .map_err(|e| TeraBoxError::Internal(format!("unparsable dlink: {e}")))?;
        let mut request = self.http.get(parsed).header("Referer", self.referer());
        if let Some(cookie) = self.jar.lock().expect("jar").header() {
            request = request.header("Cookie", cookie);
        }
        // No header at all when starting from zero: asking for `bytes=0-` invites a 206 response from
        // a server we have not established supports ranges, and a fresh `.part` is a plain GET.
        if from > 0 {
            request = request.header("Range", format!("bytes={from}-"));
        }
        let response = request.send().await?;
        let status = response.status().as_u16();
        self.jar.lock().expect("jar").absorb(&response);
        Ok(Download {
            response,
            is_range: status == reqwest::StatusCode::PARTIAL_CONTENT,
            idle: IDLE_TIMEOUT,
        })
    }

    /// Fetch one bounded span of a file. `end` is inclusive, as HTTP ranges are.
    ///
    /// Separate from [`download`](Self::download) because the two asks are different: resuming a
    /// partial wants everything from an offset, splitting a file wants exactly one span and nothing
    /// more — and a server that ignores a *bounded* range while honouring an open one is a fact worth
    /// being able to discover, so the caller can tell.
    pub async fn download_span(&self, url: &str, start: u64, end: u64) -> Result<Download> {
        let parsed = Url::parse(url)
            .map_err(|e| TeraBoxError::Internal(format!("unparsable dlink: {e}")))?;
        let request = self
            .http
            .get(parsed)
            .header("Referer", self.referer())
            .header("Range", format!("bytes={start}-{end}"));
        let request = match self.jar.lock().expect("jar").header() {
            Some(cookie) => request.header("Cookie", cookie),
            None => request,
        };
        let response = request.send().await?;
        let status = response.status().as_u16();
        self.jar.lock().expect("jar").absorb(&response);
        Ok(Download {
            response,
            is_range: status == reqwest::StatusCode::PARTIAL_CONTENT,
            idle: IDLE_TIMEOUT,
        })
    }

    /// GET raw bytes: the captcha image, which is not JSON and is not dumped.
    pub async fn get_bytes(&self, url: Url, query: &[(&'static str, String)]) -> Result<Vec<u8>> {
        let url = with_query(url, query);
        let response = self.http.get(url).timeout(API_TIMEOUT).send().await?;
        let status = response.status().as_u16();
        self.jar.lock().expect("jar").absorb(&response);
        if !(200..300).contains(&status) {
            return Err(TeraBoxError::HttpStatus {
                status,
                snippet: String::new(),
            });
        }
        Ok(response.bytes().await?.to_vec())
    }
}

/// One part of a multipart request body: the field the server names it by, the filename it travels
/// under, and the bytes.
///
/// A struct rather than a tuple because the two string fields are interchangeable at a call site and
/// swapping them would silently rename a file inside the drive.
pub struct Part {
    pub field: &'static str,
    pub filename: String,
    pub bytes: Vec<u8>,
}

/// A streaming body plus the one piece of metadata the caller needs to decide what to do with it:
/// whether the server honoured a range or is sending the whole document.
pub struct Download {
    response: reqwest::Response,
    is_range: bool,
    /// Per-chunk silence budget; see [`IDLE_TIMEOUT`]. A field rather than a constant only so
    /// tests can watch a stall happen in milliseconds instead of a minute.
    idle: Duration,
}

impl Download {
    /// The status the response arrived with, so a refusal (403 on an expired signature, 404 on a
    /// moved file) can be reported as itself instead of read out of a byte count.
    pub fn status(&self) -> u16 {
        self.response.status().as_u16()
    }

    /// How many bytes the server says this response carries. For a 206 that is the length of the
    /// range, not the file, which the caller adds to its offset. This — not the size recorded in the
    /// drive — is what a finished transfer is measured against: see `transfer`.
    pub fn content_length(&self) -> Option<u64> {
        self.response.content_length()
    }

    /// Whether the body is a continuation of bytes the caller already has.
    pub fn is_range(&self) -> bool {
        self.is_range
    }

    /// Next chunk of the body, copied out so `transfer` never names a byte-crate type of its own.
    ///
    /// Guarded by the idle watchdog: a connection that delivers nothing for [`IDLE_TIMEOUT`]
    /// is declared [`TeraBoxError::Stalled`] rather than awaited forever, which is what lets a
    /// stuck edge become a retry (re-mint the link, resume from the `.part`) instead of a hang.
    pub async fn chunk(&mut self) -> Result<Option<Vec<u8>>> {
        match tokio::time::timeout(self.idle, self.response.chunk()).await {
            Ok(chunk) => Ok(chunk?.map(|chunk| chunk.to_vec())),
            Err(_) => Err(TeraBoxError::Stalled {
                idle_secs: self.idle.as_secs(),
            }),
        }
    }
}

pub(crate) fn with_query(mut url: Url, query: &[(&'static str, String)]) -> Url {
    {
        let mut pairs = url.query_pairs_mut();
        for (k, v) in query {
            pairs.append_pair(k, v);
        }
    }
    url
}

/// One-line, capped view of a body that was not JSON — enough to name the failure without shipping
/// an HTML page into a transcript.
fn snippet(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut = flat.chars().take(180).collect::<String>();
    if flat.chars().count() > 180 {
        format!("{cut}…")
    } else {
        cut
    }
}

fn http_status(status: u16, body: &str) -> TeraBoxError {
    TeraBoxError::HttpStatus {
        status,
        snippet: snippet(body),
    }
}

/// A response body is only useful as JSON; anything else is a transport-level failure, so an HTML
/// error page and an API `errno` can never be mistaken for each other.
fn json_body(endpoint: &str, status: u16, body: &str) -> Result<serde_json::Value> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| http_status(status, body))?;
    if (200..300).contains(&status) {
        Ok(value)
    } else {
        Err(from_response(endpoint, status, &value, body))
    }
}

/// The endpoint's name for a message: the request path without its leading slash, so `/api/search`
/// reads as `api/search` — the spelling the docs and the ops already use. Derived from the URL
/// rather than passed by the caller, because a caller that could name the wrong endpoint would
/// eventually do exactly that.
fn endpoint_label(url: &Url) -> String {
    url.path().trim_matches('/').to_string()
}

/// A body's verdict on the whole request, read from the **top level** only.
///
/// A per-item code is data about an item, not a refusal to serve: `filemetas` answers `-9` for one
/// missing path inside a `200`, and a client that read that as a throttle would retry a file that
/// simply does not exist, forever.
fn freq_control(value: &serde_json::Value) -> Option<i64> {
    ["errno", "error_code"]
        .into_iter()
        .filter_map(|key| value.get(key).and_then(|v| v.as_i64()))
        .find(|code| FREQ_CONTROL.contains(code))
}

/// The refusal handed to the caller once the waits did not outlast it. The seconds spent are in the
/// message, so "wait a bit and retry" is a fact about a shared window rather than a shrug.
fn rate_limited(endpoint: String, errno: i64, waited: Duration) -> TeraBoxError {
    TeraBoxError::RateLimited {
        endpoint,
        errno,
        waited_secs: waited.as_secs(),
        retry_after_secs: None,
    }
}

/// Map an error body onto the taxonomy.
///
/// Provisional: no errno table exists yet, so text matching does the work and anything unmapped
/// surfaces as `Server` with its errno. A wrong guess stays visible instead of silently misfiled.
/// The one table that does exist is frequency control: a known "not now" is named, because the
/// advice the op would attach to it belongs to the kind, not to a message that then reads as though
/// nothing recognised the code.
fn from_response(
    endpoint: &str,
    status: u16,
    value: &serde_json::Value,
    body: &str,
) -> TeraBoxError {
    let errno = value
        .get("errno")
        .or_else(|| value.get("error_code"))
        .and_then(|v| v.as_i64());
    let message = value
        .get("error_msg")
        .or_else(|| value.get("msg"))
        .or_else(|| value.get("message"))
        .and_then(|v| v.as_str())
        .unwrap_or(body)
        .to_string();

    let Some(code) = errno.filter(|c| *c != 0) else {
        return match status {
            401 | 403 => TeraBoxError::AuthExpired,
            404 => TeraBoxError::FileGone,
            _ => TeraBoxError::Server {
                errno: errno.unwrap_or(-1),
                message,
            },
        };
    };

    let lowered = message.to_lowercase();
    if FREQ_CONTROL.contains(&code) {
        TeraBoxError::RateLimited {
            endpoint: endpoint.to_string(),
            errno: code,
            waited_secs: 0,
            retry_after_secs: None,
        }
    } else if lowered.contains("password") || lowered.contains("credential") {
        TeraBoxError::WrongPassword
    } else if lowered.contains("expire") || lowered.contains("invalid cookie") {
        TeraBoxError::AuthExpired
    } else if lowered.contains("verify") || lowered.contains("captcha") {
        TeraBoxError::ChallengeUnresolvable
    } else if lowered.contains("quota") || lowered.contains("space") {
        TeraBoxError::QuotaExceeded
    } else {
        TeraBoxError::Server {
            errno: code,
            message,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    // The hang this pins: a CDN edge that stops sending without closing the socket used to
    // freeze a pull forever (reqwest waits indefinitely by default), which is how a run could
    // sit at "2409/2410 files · 0 B/s" with no failure to retry. The idle watchdog turns the
    // silence into a named, retryable error instead.
    #[tokio::test]
    async fn a_silent_body_is_a_stall_not_a_hang() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.expect("accept");
            // Read the request head first; answering before hyper finishes sending it earns an
            // UnexpectedMessage instead of a conversation.
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            // Headers promising 100 bytes, 3 delivered, then silence with the socket held open.
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nabc")
                .await
                .expect("write");
            socket.flush().await.expect("flush");
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let client = reqwest::Client::new();
        let response = client
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect("send");
        let mut download = Download {
            response,
            is_range: false,
            idle: Duration::from_millis(150),
        };

        // Whatever chunking the partial body arrives in, the silence that follows must surface
        // as `Stalled` rather than an endless await.
        let mut stalled = false;
        for _ in 0..5 {
            match download.chunk().await {
                Ok(Some(_)) => continue,
                Ok(None) => panic!("body finished; the server promised 100 bytes"),
                Err(e) => {
                    assert!(matches!(e, TeraBoxError::Stalled { .. }), "{e}");
                    stalled = true;
                    break;
                }
            }
        }
        assert!(stalled, "the watchdog never fired");
    }

    // The misdiagnosis this pins: a connection that died mid-body read as an empty body, and an empty
    // body that is not JSON became `http 200:` — a success status standing in for a transport failure,
    // unretryable precisely because a 200 is not a refusal. Real runs showed it as a wall of `!` lines
    // naming nothing.
    #[tokio::test]
    async fn a_body_that_never_arrives_is_a_network_failure_not_an_http_200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            // Promise a hundred bytes of JSON, deliver twelve, then hang up.
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\
                      \r\n{\"errno\":0,",
                )
                .await;
            let _ = socket.flush().await;
        });

        let client = WireClient::new(Default::default(), None)
            .await
            .expect("client");
        let url = Url::parse(&format!("http://{addr}/api/share/download")).expect("url");
        let error = client
            .get_json(url, &[])
            .await
            .expect_err("a truncated body must not read as an answer");
        assert!(
            matches!(error, TeraBoxError::Network(_)),
            "a dead body read surfaced as {error}, which is what a retry path cannot recognise"
        );
    }

    // The retry only reads the body's verdict on the *request*. `filemetas` answers one missing
    // path as a top-level `errno 12` carrying `info[0].errno -9`: mistaking that per-item code for
    // a throttle would have the client wait and re-ask a file that simply is not there.
    #[test]
    fn freq_control_reads_the_request_and_not_an_item() {
        assert_eq!(
            freq_control(&serde_json::json!({"errno": 31034})),
            Some(31034),
            "the refusal observed live on api/search"
        );
        assert_eq!(
            freq_control(&serde_json::json!({"error_code": 31034})),
            Some(31034),
            "the lineage spells it both ways"
        );
        assert_eq!(
            freq_control(
                &serde_json::json!({"errno": 12, "info": [{"errno": -9}, {"errno": 31034}]})
            ),
            None,
            "a code inside an item is data about that item"
        );
        assert_eq!(
            freq_control(&serde_json::json!({"errno": 0, "list": []})),
            None
        );
        assert_eq!(freq_control(&serde_json::json!({"errno": 2})), None);
    }

    #[test]
    fn an_unmapped_code_stays_an_unmapped_code() {
        // The table is freq control and nothing else: a guess about a code nobody has read belongs
        // in `Server`, where a wrong guess keeps showing up in the wire dump.
        let error = from_response(
            "api/search",
            200,
            &serde_json::json!({"errno": 2, "error_msg": "Parameters is not illegal"}),
            "{}",
        );
        assert!(
            matches!(error, TeraBoxError::Server { errno: 2, .. }),
            "{error}"
        );

        let error = from_response(
            "api/list",
            429,
            &serde_json::json!({"errno": 31034}),
            "{\"errno\":31034}",
        );
        match error {
            TeraBoxError::RateLimited {
                endpoint,
                errno,
                waited_secs,
                retry_after_secs,
            } => {
                assert_eq!((endpoint.as_str(), errno), ("api/list", 31034));
                // A status refused outright was never waited on: the retries belong to the body
                // shape the service actually answers, and inventing patience here would report a
                // retry that did not happen.
                assert_eq!((waited_secs, retry_after_secs), (0, None));
            }
            other => panic!("expected RateLimited, got {other}"),
        }
    }

    #[test]
    fn an_endpoint_names_itself_from_its_own_path() {
        assert_eq!(
            endpoint_label(&Url::parse("https://x/api/search").expect("url")),
            "api/search"
        );
        assert_eq!(
            endpoint_label(&Url::parse("https://x/captcha/getslide").expect("url")),
            "captcha/getslide"
        );
    }
}

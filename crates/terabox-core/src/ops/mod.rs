//! The operation set every face binds to: human CLI, `--json`, and the MCP server all call these.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::cache::ListingCache;
use crate::config::{Config, Paths};
use crate::error::{Result, TeraBoxError};
use crate::progress::{Event, Reporter};
use crate::session::Session;
use crate::wire::WireClient;
use crate::wire::endpoints::SESSION_COOKIE;

pub use crate::session::LoginStep;

/// What `terabox auth status` reports.
#[derive(Debug, Clone, Serialize)]
pub struct AccountStatus {
    /// The profile the status was taken from, so a report says who it is about.
    pub profile: String,
    pub email: String,
    /// The account name reported by TeraBox (e.g. `USER[hex-id]` or a chosen display name), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub tier: String,
    pub quota_used: Option<u64>,
    pub quota_total: Option<u64>,
    /// Unix seconds of the last successful authentication.
    pub signed_in_at: i64,
    pub secret_store: &'static str,
}

/// One row of `terabox auth list`. Read from the registry and the secret store alone: listing the
/// accounts must work with the network down, and must not spend a quota call per profile.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileInfo {
    pub profile: String,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub active: bool,
    /// False for a profile a challenge left half-finished: registered, but no session was ever
    /// earned for it.
    pub signed_in: bool,
    pub signed_in_at: Option<i64>,
    pub secret_store: &'static str,
    pub save_password: bool,
}

/// One row of `terabox auth status --all`. Flat rather than a nested result, because the whole point
/// of `--all` is that one dead session must not sink the report on the others: every profile answers,
/// usable or not.
#[derive(Debug, Clone, Serialize)]
pub struct ProfileStatus {
    pub profile: String,
    pub email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    pub active: bool,
    pub valid: bool,
    /// Why it is not usable, when it is not — the taxonomy kind, e.g. `AuthRequired`.
    pub error: Option<String>,
    pub tier: Option<String>,
    pub quota_used: Option<u64>,
    pub quota_total: Option<u64>,
    pub signed_in_at: Option<i64>,
    pub secret_store: &'static str,
}

/// The account a command acts as, resolved once so every part of a run agrees about who it is.
///
/// The device id travels with it rather than being read from config at each call site: cookies and
/// `devuid` must come from the same profile, and a desktop call carrying one account's session and
/// another's device identity is the exact mix this change exists to make impossible.
#[derive(Debug, Clone)]
pub struct ActiveAccount {
    pub name: String,
    /// The identity the session and password are stored under.
    pub email: String,
    pub devuid: String,
    pub save_password: bool,
    pub target_dir: Option<std::path::PathBuf>,
    pub save_to: Option<String>,
}

/// One drive entry.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Last modification, unix seconds, when the API reports it.
    pub mtime: Option<u64>,
    /// Small thumbnail URL reported by `api/list` / `api/search` for images and videos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    /// Larger preview image URL (`thumbs.url3` / `url2` / `url1`), when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// Server-recorded creation digest from `api/list` / `api/search` (content MD5 for single-block
    /// or instant-claimed files; `md5(JSON.stringify(block_list))` for multi-block uploads — matching
    /// `(size, md5)` proves identity, though identical bytes created via different routes can differ).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    /// The drive's own numeric id for the entry, reported by `api/list` and `api/search`. Skipped
    /// while unknown so existing `--json` output does not change shape.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_id: Option<u64>,
}

/// Recursive file, folder, and byte counts for one drive folder.
#[derive(Debug, Clone, Default, Serialize)]
pub struct FolderCount {
    pub path: String,
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
    pub failures: Vec<Failure>,
}

/// One row of `terabox transfers clean`: a partial it declined to remove, and why.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Refused {
    pub key: String,
    pub target: Option<std::path::PathBuf>,
    pub reason: &'static str,
}

/// What a clean did. Both lists are the same rows `list` would have shown, so nothing is removed that
/// the user could not see first.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Cleanup {
    pub removed: Vec<crate::transfer::Job>,
    pub refused: Vec<Refused>,
}

/// What a `del` did: every path the drive accepted for deletion, and every one it could not take.
/// One shape for one path and many, mirroring [`Report`]: the caller does not branch on a count.
#[derive(Debug, Clone, Serialize)]
pub struct DeleteReport {
    pub deleted: Vec<String>,
    pub failures: Vec<Failure>,
}

impl DeleteReport {
    /// True when nothing went wrong, for the same reason [`Report::complete`] exists.
    pub fn complete(&self) -> bool {
        self.failures.is_empty()
    }
}

/// What a `mkdir` did: the folder the drive accepted for creation. One path per call, and no
/// failure list — an existing path is a refusal ([`TeraBoxError::TargetExists`]) before anything
/// is created, not a report row, because the alternative is the timestamped twin (see
/// [`Ops::mkdir`]).
#[derive(Debug, Clone, Serialize)]
pub struct MkdirReport {
    /// The created folder, normalised to a leading slash.
    pub created: String,
}

/// What a `rename` did: the path the drive held, and the path the service accepted renaming it
/// to. Acceptance is the bar — the async task is not polled (the delete convention), so `to`
/// names what was asked for and accepted, not what a later listing confirmed.
#[derive(Debug, Clone, Serialize)]
pub struct RenameReport {
    pub from: String,
    pub to: String,
}

/// One path accepted by a `move` operation: the source path and the target path it moved to.
#[derive(Debug, Clone, Serialize)]
pub struct MoveItem {
    pub from: String,
    pub to: String,
}

/// What a `move` did: every source/target pair accepted by `api/filemanager?opera=move`. Same
/// acceptance bar as [`RenameReport`] and [`CopyReport`] (`async=2`, no `taskid` polling).
#[derive(Debug, Clone, Serialize)]
pub struct MoveReport {
    pub moved: Vec<MoveItem>,
}

/// One path accepted by a `copy` operation: the source path and the target path it was copied to.
#[derive(Debug, Clone, Serialize)]
pub struct CopyItem {
    pub from: String,
    pub to: String,
}

/// What a `copy` did: every source/target pair accepted by `api/filemanager?opera=copy`. Same
/// acceptance bar as [`MoveReport`] (`async=2`, no `taskid` polling).
#[derive(Debug, Clone, Serialize)]
pub struct CopyReport {
    pub copied: Vec<CopyItem>,
}

/// What a `search` found: the entries the server named, and whether the walk stopped with
/// matches still unasked. `truncated` is the honesty bit — a capped result set must never
/// render as "that is everything" — and `reason` names which bound stopped the walk so a
/// face can say *why* there may be more: `"limit"` (the caller's cap was reached),
/// `"page-cap"` ([`SEARCH_MAX_PAGES`] walked with the server still holding more), or
/// `"rate-limited"` (the server refused to go on asking — see [`SearchReport::stopped_by]).
#[derive(Debug, Clone, Serialize)]
pub struct SearchReport {
    pub entries: Vec<Entry>,
    pub truncated: bool,
    /// Which bound stopped the walk, when one did; `None` when the server said the result
    /// set was exhausted (or named nothing at all).
    pub reason: Option<&'static str>,
    /// Entries the server returned across the walked pages, BEFORE dedupe and filtering —
    /// what was asked, not what was kept. An empty answer names this count so it reads as
    /// "N matches asked, none kept" rather than an unverified "nothing matched". Additive
    /// for the `--json` face.
    pub seen: usize,
    /// Pages the walk asked for, the refused one included. A walk that stopped names the page it
    /// stopped on, so "of 30" describes what was actually asked rather than the budget.
    pub pages: u32,
    /// Why the walk stopped short of failing, in the words the refusal itself was given in — set
    /// only when a refusal arrived with pages already paid for. Core composes it from the error's
    /// own Display, so no face can re-word a fact about the server or lose the seconds that were
    /// already waited.
    pub stopped_by: Option<String>,
}

impl SearchReport {
    /// The report of a command that never got a page: no rows, nothing counted, no bound reached.
    /// Deliberately not `truncated` and not `reason: Some("rate-limited")` — those describe a walk
    /// that ran and was cut short. This is the shape of "the ask did not happen", which is what a
    /// no-ask-tier answer and a cache-served refusal both have to report so that empty rows cannot be
    /// read as the server's "nothing matched".
    pub fn unasked() -> Self {
        Self {
            entries: Vec::new(),
            truncated: false,
            reason: None,
            seen: 0,
            pages: 0,
            stopped_by: None,
        }
    }
}

/// What a share creation was asked to do. The default is the service's own dialog default: a
/// public link that never expires.
#[derive(Debug, Clone, Default)]
pub struct ShareCreate {
    /// Days the link lives. The value rides to the server as given; 7, 30 and 0 (forever) are
    /// what the service's own share dialog offers.
    pub period: u32,
    /// A 4-letter/digit access code. `None` is a public link.
    pub password: Option<String>,
}

/// A share link the drive created.
#[derive(Debug, Clone, Serialize)]
pub struct CreatedShare {
    /// The link to hand out, exactly as the service spelled it (a mirror-domain `/s/<code>` URL).
    pub link: String,
    pub shorturl: Option<String>,
    pub shareid: Option<u64>,
    /// The access code, echoed back so the JSON face carries what the human face prints.
    pub password: Option<String>,
    /// Unix seconds the link dies at; `None` on a forever link.
    pub expires_at: Option<u64>,
}

/// What a `get` was asked to do.
///
/// A struct rather than a long positional list, because the folder walk adds depth and concurrency on
/// top of these, and six `bool`/`Option` arguments in a row are unreadable at the call site — which is
/// exactly how a `force` and a `recursive` get swapped.
#[derive(Debug, Clone)]
pub struct Fetch {
    pub to: Option<std::path::PathBuf>,
    pub force: bool,
    pub recursive: bool,
    pub allow_root: bool,
    /// How many folder levels to descend beneath the source. `None` is all the way down.
    pub depth: Option<usize>,
    /// Files fetched at once. This is the cap a folder of thousands of files needs: it bounds
    /// concurrent byte streams rather than a job count, so the walk can queue every leaf it lists
    /// without that becoming that many open sockets.
    pub concurrency: usize,
    /// Byte spans to fetch one large file in at once. `1` is a single stream.
    ///
    /// This is the knob the speed ceiling is decided by, and it is a fact about the server rather than
    /// the client: it only helps if the ceiling is per connection. Left at 1 until measured.
    pub spans: usize,
    /// Count the whole tree before fetching, so totals are exact from the first tick. Opt-in: it costs
    /// every listing up front and holds the job list, which is exactly what the lazy walk avoids.
    pub pre_count: bool,
    /// Drive folder a share's files are staged into — **only on the fallback route**: when the
    /// server refuses the direct share dlink (`share/download`) with its verify gate, the share
    /// is saved here, pulled, and the copy deleted again. The direct route never touches the
    /// drive.
    ///
    /// `None` means the caller said nothing, which is what lets the profile's own `save_to` answer;
    /// a `Some` from the CLI's default value would have made that setting unreachable.
    pub save_to: Option<String>,
    /// Leave the staged drive copy behind after a successful pull. The default deletes it: a free
    /// account's quota is finite and the copy is worth nothing once the bytes are local.
    pub keep_copy: bool,
    /// Answer the server's anti-bot drag challenge automatically if a share save ever raises one,
    /// and retry the save once with the ticket it earned. On by default: the challenge is headless
    /// — a puzzle solved by template matching, no browser and no user. The save's primary key is
    /// the desktop request dressing (`share_transfer`); this is the fallback for a challenge
    /// stacked on top. Switching it off lets such a refusal stand as `ShareVerifyRequired`.
    pub solve_captcha: bool,
    /// When redeeming a `terabox://transfer/` invoker ticket that matched a secondary profile,
    /// hand off `download_share_items` (`POST /api/sharedownload` + CDN pulls) back to the active
    /// profile (e.g. to mint premium `vip` dlinks). Opt-in; `download_self_items` always stays on
    /// the matched profile.
    pub invoker_handover: bool,
}

/// How many files a folder pull fetches at once unless asked otherwise. Four keeps a wide folder
/// moving without turning one client into an abusive number of parallel connections on a free tier.
pub const DEFAULT_CONCURRENCY: usize = 4;

/// Default parallel files for a premium account, where per-file throttling is lifted and wider
/// fan-out saturates the line without hammering link minting.
pub const PREMIUM_CONCURRENCY: usize = 24;

/// Recommended default concurrency for a reported account tier (`"premium"` vs free/unknown).
pub fn default_concurrency_for_tier(tier: &str) -> usize {
    if tier.eq_ignore_ascii_case("premium") {
        PREMIUM_CONCURRENCY
    } else {
        DEFAULT_CONCURRENCY
    }
}

/// Spans per file until the server is measured. One: until data says a second connection raises the
/// ceiling for the same file rather than sharing the first one's, splitting is extra load for free.
pub const DEFAULT_SPANS: usize = 1;

/// The drive folder a share is staged into when neither the command line nor the profile named one.
pub const DEFAULT_SAVE_TO: &str = "/terabox-rs";

/// How many paths one filemanager delete carries. The server's own refusal for a longer list is
/// `errno 3` — "batch operations exceed the quantity limit (currently set at 100)" — so this is
/// the service's ceiling, not a chosen comfort number.
pub const DELETE_BATCH: usize = 100;

/// Entries one `api/search` page asks for. 100 is live-confirmed; whether the server honours
/// a larger `num` is untested, so the ask stays at the proven size and the walk pages instead.
pub const SEARCH_PAGE_SIZE: u32 = 100;

/// Pages one search walks before it stops and reports truncation — the share-ls `max_requests`
/// convention: a broad key must not hammer the API (or trip its abuse checks) on one command.
/// With [`SEARCH_PAGE_SIZE`] this bounds a search at 3000 entries. The budget is sized for
/// file-heavy drives: a key can match thousands of files and only a handful of folders, and
/// the old 1000-entry budget usually kept zero folders on such a drive. Live observation:
/// the server does not honor global time ordering despite `order=time&desc=1`, pagination
/// shifts between runs, and no server-side folder filter exists — seeing more of the stream
/// is the only lever. 30 pages for ALL searches (not just folders-only) is the user's
/// recorded decision.
pub const SEARCH_MAX_PAGES: u32 = 30;

/// What a search was asked for: the key, the scope it is matched in, and the cap. A struct because
/// the walk has two entry points now — the finished report, and the same walk with a live channel —
/// and six positional arguments repeated at every call site is how `--folders-only` ends up in the
/// `--limit` seat. The shape [`Fetch`] and [`Put`] already give the transfer ops.
#[derive(Debug, Clone)]
pub struct SearchQuery {
    /// What to look for. Empty or whitespace-only is refused before any request, because a client
    /// that sent it would get a listing of the scope rather than an answer to the question.
    pub key: String,
    /// The folder `key` is matched against, normalised by the walk like [`Ops::list`]'s path.
    pub dir: String,
    /// Match everything under `dir`, or `dir`'s own entries only.
    pub recursive: bool,
    /// Keep only directories. Client-side, applied during the walk, so `limit` counts folders.
    pub folders_only: bool,
    /// How many entries to hold, and the bound the walk stops at.
    pub limit: u32,
}

impl Default for Fetch {
    fn default() -> Self {
        Self {
            to: None,
            force: false,
            recursive: false,
            allow_root: false,
            depth: None,
            concurrency: DEFAULT_CONCURRENCY,
            spans: DEFAULT_SPANS,
            pre_count: false,
            save_to: None,
            keep_copy: false,
            solve_captcha: true,
            invoker_handover: false,
        }
    }
}

/// What the source turned out to be, as the server answered it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    File,
    Folder,
}

/// One thing that went wrong inside a pull, named by the path it happened to.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Failure {
    pub path: String,
    pub reason: String,
}

/// What `get` delivered: every file it placed, and every path it could not.
///
/// One shape for a file and a folder alike, because the *server* decides which the source was — a
/// caller forced to branch on `isdir` would be handling a fact it could not know when it built the
/// request. A single file is simply a report with one entry.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Report {
    /// The drive path asked for, normalised to a leading slash.
    pub path: String,
    /// File or folder, decided by the server rather than inferred by the caller from the entry count:
    /// a folder holding exactly one file must not be reportable as a file.
    pub kind: Kind,
    pub files: Vec<crate::transfer::Outcome>,
    pub failures: Vec<Failure>,
    /// What the run said about itself while it went: a throughput verdict, in `cap`'s words.
    ///
    /// Carried on the report and emitted live as [`Event::Notice`], not one or the other. The event is
    /// how a terminal sees the stall as it happens; this field is how a script that never watched the
    /// stream learns the reason its run moved 100 KiB/s.
    pub notices: Vec<crate::cap::Notice>,
}

/// What [`Ops::share_save_to_drive`] transferred into the signed-in account's drive.
#[derive(Debug, Clone, Serialize)]
pub struct ShareSaveReport {
    pub link: String,
    pub to: String,
    pub kind: Kind,
    pub saved: usize,
    pub skipped: usize,
    pub folders: usize,
    pub paths: Vec<String>,
}

/// Duplicate file groups found under a drive folder.
#[derive(Debug, Clone, Serialize)]
pub struct DupesReport {
    pub path: String,
    pub recursive: bool,
    pub groups: Vec<DupeGroup>,
    pub duplicate_files: usize,
    pub wasted_bytes: u64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted: Option<DeleteReport>,
}

/// A pull's outcome inside the concurrent stream, where a failure must become an item rather than
/// ending the stream.
enum Pulled {
    Done(crate::transfer::Outcome),
    Failed(Failure),
    /// The pull was stopped by the run's token: not a loss to report, and the drain ends the run
    /// on it, retiring every row still open as cancelled rather than failed.
    Cancelled,
}

/// Where a retried pull gets a fresh link from, per route: a drive path re-asks `filemetas`,
/// a share path re-resolves through `share/download` (whose sign refreshes itself if it aged
/// out in the meantime). An enum rather than a closure because both routes need `&Ops`-shaped
/// state and a boxed-future closure would only add indirection.
enum Relink<'a> {
    Drive {
        ops: &'a Ops,
    },
    Share {
        links: Arc<crate::share::ShareLinks<'a>>,
        leaves: Arc<HashMap<String, crate::share::ShareLeaf>>,
    },
}

impl Relink<'_> {
    async fn get(&self, path: &str) -> Result<String> {
        match self {
            Self::Drive { ops } => ops.drive_dlink(path).await,
            Self::Share { links, leaves } => {
                let leaf = leaves.get(path).ok_or_else(|| {
                    TeraBoxError::Internal(format!("{path}: no share leaf to re-resolve"))
                })?;
                links.dlink(leaf).await
            }
        }
    }
}

/// How far ahead of the fan-out `pull_all` looks for a file to measure the line with.
///
/// Bounded on purpose, and generously so: the first file that has work to do is nearly always among
/// the first few rows of a walk, and a window this wide costs a handful of presence checks on the
/// resume case it exists to protect.
const PEEK_LIMIT: usize = 32;

/// How many links ahead of the download slots the direct share route keeps resolving: twice the
/// budget, clamped to 4..32, and never zero (`buffer_unordered(0)` panics).
///
/// Why a window at all, and why this wide, is *Intake never sets the ceiling* in architecture.md.
const LINK_LOOKAHEAD_PER_SLOT: usize = 2;
const LINK_LOOKAHEAD_MIN: usize = 4;
const LINK_LOOKAHEAD_MAX: usize = 32;

fn link_lookahead(concurrency: usize) -> usize {
    (concurrency.max(1) * LINK_LOOKAHEAD_PER_SLOT).clamp(LINK_LOOKAHEAD_MIN, LINK_LOOKAHEAD_MAX)
}

/// How many times a refused dlink mint is asked again after the first try.
///
/// Two, not one. A live 12-way share run showed a single retry recovering 17 of 35 refused mints: the
/// refusals come in bursts, so a second ask is a coin flip the first one lost rather than a foregone
/// failure.
const MINT_RETRIES: usize = 2;

/// Width of the window a refused mint's delay is spread across.
const MINT_SPREAD: std::time::Duration = std::time::Duration::from_millis(2_000);

/// The part of a mint's retry delay that grows with the attempt, doubled each time.
const MINT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// Ceiling on that growing part, so a pathological attempt number cannot outlast a run's patience.
const MINT_BACKOFF_MAX: std::time::Duration = std::time::Duration::from_millis(6_000);

/// How long a refused dlink mint waits before asking again.
///
/// Spread by path rather than drawn at random, because the failure this answers is *lockstep*: one live
/// run logged 17 refused mints inside the same second — the whole lookahead window hits a single
/// server-side rate limit, and with a fixed sleep all 17 come back together 400 ms later and hit it
/// again. Hashing the path spreads a window across [`MINT_SPREAD`], which is what actually breaks the
/// herd, and keeps the schedule reproducible for a test and for a `--wire-dump` replay. Growing with
/// the attempt then lands a second-round retry in a different part of the spread than its first.
fn mint_retry_delay(path: &str, attempt: usize) -> std::time::Duration {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    let spread = hasher.finish() % MINT_SPREAD.as_millis() as u64;
    let growth = MINT_BACKOFF.as_millis() as u64
        * (1u64 << u32::try_from(attempt.saturating_sub(1)).unwrap_or(5));
    std::time::Duration::from_millis(spread + growth.min(MINT_BACKOFF_MAX.as_millis() as u64))
}

/// Whether a failed pull is worth re-minting its link for: transport-level failures, the idle
/// watchdog's `Stalled`, and the HTTP refusals a dead, sick, or expired link answers with. A 400
/// or an API errno is not one of those — re-minting cannot fix a request the server understood
/// and rejected.
fn retryable_link_error(e: &TeraBoxError) -> bool {
    match e {
        TeraBoxError::Network(_) | TeraBoxError::Stalled { .. } => true,
        TeraBoxError::HttpStatus { status, .. } => {
            matches!(status, 403 | 404 | 408 | 425 | 429 | 500..=599)
        }
        _ => false,
    }
}

/// Wrap a sink to remember which rows `Started` opened and which retirement closed, so a cancelled
/// drain can retire exactly the rows still open. The tracking has to ride on the event stream
/// because the engine fires `Started` deep inside a pull or push — after a resume probe, after a
/// precreate — and the drain cannot know from its own results which rows ever existed.
fn track_open_rows(report: Reporter, opened: Arc<std::sync::Mutex<HashSet<u64>>>) -> Reporter {
    Arc::new(move |event| {
        match &event {
            Event::Started { id, .. } => {
                opened.lock().expect("open rows").insert(*id);
            }
            Event::Fetched { id, .. } | Event::Uploaded { id, .. } => {
                opened.lock().expect("open rows").remove(id);
            }
            Event::Failed { id: Some(id), .. } => {
                opened.lock().expect("open rows").remove(id);
            }
            _ => {}
        }
        report(event);
    })
}

/// Retire every row a cancelled run opened and never closed, as [`Event::Cancelled`] rather than
/// `Failed`: the bytes on disk are kept and resumable, and a face that rendered the stop as a
/// failure would blame the service for the user's own choice. A stop that opened no row names
/// itself once with `None`, so every cancelled run says so on the stream, not only in its result.
fn retire_open_rows(report: &Reporter, opened: &std::sync::Mutex<HashSet<u64>>) {
    let mut opened = opened.lock().expect("open rows");
    if opened.is_empty() {
        report(Event::Cancelled { id: None });
        return;
    }
    // Sorted so the retirements arrive in the order the rows were opened, not the hash's whim.
    let mut ids: Vec<u64> = opened.drain().collect();
    ids.sort_unstable();
    for id in ids {
        report(Event::Cancelled { id: Some(id) });
    }
}

/// The server's own per-request save allowance, which every `share/transfer` answer announces
/// (`quantity_limit`: 20 on free accounts, live-confirmed; premium accounts announce more —
/// 500 is the paid default). Saving in batches of *this* is what lets one
/// client serve both tiers without configuration.
fn announced_quantity_limit(value: &serde_json::Value) -> Option<usize> {
    value
        .get("quantity_limit")
        .and_then(|v| v.as_u64())
        .filter(|n| *n > 0)
        .map(|n| n as usize)
}

/// Whether a transfer answer is the save-quota refusal (`errno 120`, top-level or per item —
/// the desktop app's own handler for 120 opens the buy dialog).
fn transfer_hit_quota(value: &serde_json::Value) -> bool {
    let is_120 = |v: &serde_json::Value| v.get("errno").and_then(|n| n.as_i64()) == Some(120);
    is_120(value)
        || value
            .get("info")
            .and_then(|v| v.as_array())
            .is_some_and(|items| items.iter().any(is_120))
}

/// The `vip` flag out of a membership answer, or `None` when the answer carries no member info
/// (anonymous, or a shape that moved). Reads all spellings the service has been seen to use.
fn vip_flag_from(value: &serde_json::Value) -> Option<u8> {
    let member = value.pointer("/data/member_info")?;
    let level = number_lenient(member, &["vip_level", "is_vip_level"]).unwrap_or(0);
    let is_vip = number_lenient(member, &["is_vip"]).unwrap_or(0);
    let vip_type = number_lenient(member, &["vip_type"]).unwrap_or(0);
    let is_vip_bool = u64::from(
        member
            .get("is_vip")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    );
    let vip_type_bool = u64::from(
        member
            .get("vip_type")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
    );
    Some(
        u8::try_from(
            level
                .max(is_vip)
                .max(vip_type)
                .max(is_vip_bool)
                .max(vip_type_bool),
        )
        .unwrap_or(u8::MAX),
    )
}

impl Report {
    /// True when nothing went wrong. Kept on the type so the CLI reads the fact rather than
    /// reimplementing it from two `Vec` lengths.
    pub fn complete(&self) -> bool {
        self.failures.is_empty()
    }
}

/// Which refusal a directory source deserves, if any.
///
/// Pure, and separate from the call that discovers the directory, because this is the guard between a
/// mistyped `get /` and a whole-drive pull: it has to be testable without a server. `-r` says "folders
/// too" and `--allow-root` says "and I mean all of it", so reaching the root needs both and neither
/// flag can opt into the whole drive by itself.
fn folder_guard(dir: &str, fetch: &Fetch) -> Option<TeraBoxError> {
    let norm = drive_path(dir);
    if !fetch.recursive {
        return Some(TeraBoxError::NeedsRecursive(norm));
    }
    if norm == "/" && !fetch.allow_root {
        return Some(TeraBoxError::DriveRoot(norm));
    }
    None
}

/// Which refusal a delete deserves, before anything is asked. Pure for the same reason
/// [`folder_guard`] is — and public because a face has to run it *before* prompting: a
/// confirmation whose answer would be refused anyway is worse than no prompt at all. Stricter
/// than the fetch guard: the drive root is refused outright, with no `--allow-root` escape,
/// because a delete has no re-run that gets the data back. One shell glob away from naming the
/// root is one glob away from an empty drive.
pub fn delete_guard(paths: &[String]) -> Option<TeraBoxError> {
    if paths.is_empty() {
        return Some(TeraBoxError::Internal(
            "nothing named to delete".to_string(),
        ));
    }
    if paths.iter().any(|path| drive_path(path) == "/") {
        return Some(TeraBoxError::DriveRoot("/".to_string()));
    }
    None
}

/// Which refusal a rename deserves, before anything is asked. Pure for the same reason
/// [`delete_guard`] is: the new name is a client-side contract — the wire shape carries a bare
/// name beside the source path, so a slash-bearing "name" would ask for a different operation
/// than the one the user named — and the root is refused outright, like a delete: renaming the
/// whole drive is not a thing the service offers, and one mistyped argument away from asking is
/// one too many.
fn rename_guard(src: &str, newname: &str) -> Option<TeraBoxError> {
    if drive_path(src) == "/" {
        return Some(TeraBoxError::DriveRoot("/".to_string()));
    }
    if newname.is_empty() {
        return Some(TeraBoxError::Internal("the new name is empty".to_string()));
    }
    if newname.contains('/') {
        return Some(TeraBoxError::Internal(format!(
            "{newname}: a rename takes a bare name, not a path — a different folder is a move"
        )));
    }
    if newname == "." || newname == ".." {
        return Some(TeraBoxError::Internal(format!(
            "{newname}: a directory alias is not a name the drive can hold"
        )));
    }
    None
}

/// Which refusal a filemanager move/copy deserves before anything is asked: empty source list or
/// targeting the drive root `/`.
fn transfer_paths_guard(paths: &[String], verb: &str) -> Option<TeraBoxError> {
    if paths.is_empty() {
        return Some(TeraBoxError::Internal(format!("nothing named to {verb}")));
    }
    if paths.iter().any(|path| drive_path(path) == "/") {
        return Some(TeraBoxError::DriveRoot("/".to_string()));
    }
    None
}

/// True when `candidate` is strictly inside `ancestor` (e.g. `/A/sub` under `/A`, but not `/AB`).
fn is_descendant(ancestor: &str, candidate: &str) -> bool {
    candidate.len() > ancestor.len()
        && candidate.starts_with(ancestor)
        && candidate.as_bytes()[ancestor.len()] == b'/'
}

/// The per-item rows of a partially-refused filemanager answer (`errno 17` is the partial shape
/// the service uses elsewhere), matched back to the paths that were asked for. `None` when the
/// answer carries no per-item truth — the whole batch is then one refusal, which the caller names.
fn delete_items(value: &serde_json::Value, batch: &[String]) -> Option<Vec<(String, i64)>> {
    let items = value.get("info")?.as_array()?;
    let mut rows = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let path = match text(item, &["path"]) {
            Some(path) if batch.contains(&path) => path,
            // An answer without a path is matched back by request order — the endpoint answers
            // one info entry per target.
            _ => batch.get(i)?.clone(),
        };
        rows.push((
            path,
            item.get("errno").and_then(|v| v.as_i64()).unwrap_or(0),
        ));
    }
    if rows.is_empty() { None } else { Some(rows) }
}

/// Why one path of a partially-refused delete could not go, in words. A report row carries no
/// variant, so the codes the taxonomy knows have to be named here as well: `-9` is what
/// `filemetas` answers for a missing path (live-confirmed), `-6` the expired session — see
/// [`filemanager_refusal`].
fn delete_refusal_reason(errno: i64) -> String {
    if errno == -9 {
        "the drive holds no such path".to_string()
    } else if errno == -6 {
        "the session expired: run `terabox auth login` again".to_string()
    } else if errno == 111 {
        "another file operation is still running (errno 111)".to_string()
    } else {
        format!("filemanager refused (errno {errno})")
    }
}

/// A whole-batch filemanager refusal, in the taxonomy: `-6` is the service's `user not login`, `-9`
/// a path the drive does not hold, and anything else keeps its number with the server's own words
/// beside it. Why the mapping belongs at the site that reads the answer: `architecture.md`, *Errors*.
fn filemanager_refusal(value: &serde_json::Value, path: &str) -> TeraBoxError {
    let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
    match errno {
        -6 => TeraBoxError::AuthExpired,
        -9 => TeraBoxError::NoSuchPath(path.to_string()),
        _ => {
            let reason = match text(value, &["errmsg", "error_msg", "show_msg", "message"])
                .filter(|msg| !msg.is_empty())
            {
                Some(msg) => format!("filemanager refused: {msg}"),
                None => "filemanager refused".to_string(),
            };
            TeraBoxError::Server {
                errno,
                message: format!("{path}: {reason}"),
            }
        }
    }
}

/// A drive *read* that refused the whole request rather than answering about the path. Only the auth
/// code is a refusal: `filemetas` also answers `errno 12` when a batch holds a missing member, and
/// that is an answer about the paths, not a rejection of the caller — see [`Ops::staged_listing`].
fn probe_refusal(value: &serde_json::Value) -> Option<TeraBoxError> {
    (value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0) == -6)
        .then_some(TeraBoxError::AuthExpired)
}

/// The acceptance bar for a single-path filemanager write (rename, move): `errno 0` — or an
/// answer that names no errno, which the delete reads the same way — means the drive took the
/// task. The `taskid` is not polled: acceptance is the bar the staged-copy cleanup already
/// holds, and a refusal of the one path asked for is the whole command's answer, so it becomes
/// a typed error a script can branch on (the single-path delete convention).
fn filemanager_accepted(value: &serde_json::Value, path: &str) -> Result<()> {
    let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
    if errno != 0 {
        return Err(filemanager_refusal(value, path));
    }
    Ok(())
}

/// The service's own rule for a share access code: exactly four letters or digits. Checked here
/// as well as in the face's argument parser, because every face gets the same rule — the code
/// rides to the server verbatim and a wrong-shaped one is refused there with no useful message.
fn share_pwd_ok(pwd: &str) -> bool {
    pwd.chars().count() == 4 && pwd.chars().all(|c| c.is_ascii_alphanumeric())
}

mod auth;
mod dry_run;
mod fs;
mod get;
mod get_share;
mod list_search;
mod put;
#[cfg(test)]
mod tests;
mod trash;

pub use dry_run::{DryRunAction, DryRunDirection, DryRunItem, DryRunReport};

pub use list_search::{DupeGroup, find_dupes, has_copy_suffix};
#[cfg(test)]
use put::plan_put;
pub use put::{Put, PutReport};
pub use trash::{
    ShareCancelReport, ShareListReport, ShareRecord, TrashClearReport, TrashDeleteReport,
    TrashEntry, TrashRestoreReport, share_ids_guard, trash_ids_guard,
};

struct TransferPoolState {
    next_op: u64,
    active_ops: HashMap<u64, usize>,
    in_flight: usize,
    waiters: std::collections::VecDeque<tokio::sync::oneshot::Sender<TransferPermit>>,
}

impl TransferPoolState {
    fn limit(&self) -> usize {
        self.active_ops.values().copied().max().unwrap_or(1).max(1)
    }
}

/// Shared transfer slot pool across all concurrent `get`/`put` operations on one [`Ops`] instance.
///
/// Each active transfer registers its requested concurrency; the global slot limit is the maximum
/// requested concurrency across active operations so multiple concurrent UI/MCP transfers share a
/// single pool (e.g. 24 slots total on premium) instead of multiplying streams per transfer.
pub(crate) struct TransferPool {
    state: Mutex<TransferPoolState>,
}

impl TransferPool {
    fn new() -> Self {
        Self {
            state: Mutex::new(TransferPoolState {
                next_op: 1,
                active_ops: HashMap::new(),
                in_flight: 0,
                waiters: std::collections::VecDeque::new(),
            }),
        }
    }

    pub(crate) fn register_op(self: &Arc<Self>, concurrency: usize) -> OpBudgetGuard {
        let mut st = self.state.lock().expect("transfer pool");
        let id = st.next_op;
        st.next_op += 1;
        st.active_ops.insert(id, concurrency.max(1));
        self.dispatch_locked(&mut st);
        OpBudgetGuard {
            pool: Arc::clone(self),
            id,
        }
    }

    fn dispatch_locked(self: &Arc<Self>, st: &mut TransferPoolState) {
        let limit = st.limit();
        while st.in_flight < limit {
            let Some(tx) = st.waiters.pop_front() else {
                break;
            };
            let permit = TransferPermit {
                pool: Arc::clone(self),
                armed: true,
            };
            match tx.send(permit) {
                Ok(()) => st.in_flight += 1,
                // Receiver cancelled before dispatch: disarm before dropping so `Drop` never
                // re-acquires `self.state` while we hold the lock.
                Err(mut returned) => returned.armed = false,
            }
        }
    }

    pub(crate) async fn acquire(
        self: &Arc<Self>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<TransferPermit> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let rx = {
            let mut st = self.state.lock().expect("transfer pool");
            while st.waiters.front().is_some_and(|tx| tx.is_closed()) {
                st.waiters.pop_front();
            }
            if st.in_flight < st.limit() && st.waiters.is_empty() {
                st.in_flight += 1;
                return Ok(TransferPermit {
                    pool: Arc::clone(self),
                    armed: true,
                });
            }
            let (tx, rx) = tokio::sync::oneshot::channel();
            st.waiters.push_back(tx);
            self.dispatch_locked(&mut st);
            rx
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(TeraBoxError::Cancelled),
            res = rx => res.map_err(|_| TeraBoxError::Cancelled),
        }
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.state.lock().expect("transfer pool").in_flight
    }
}

pub(crate) struct OpBudgetGuard {
    pool: Arc<TransferPool>,
    id: u64,
}

impl Drop for OpBudgetGuard {
    fn drop(&mut self) {
        let mut st = self.pool.state.lock().expect("transfer pool");
        st.active_ops.remove(&self.id);
        self.pool.dispatch_locked(&mut st);
    }
}

pub(crate) struct TransferPermit {
    pool: Arc<TransferPool>,
    armed: bool,
}

impl Drop for TransferPermit {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut st = self.pool.state.lock().expect("transfer pool");
        st.in_flight = st.in_flight.saturating_sub(1);
        self.pool.dispatch_locked(&mut st);
    }
}

pub struct Ops {
    session: Session,
    paths: Paths,
    /// The signed-in account's own `vip` flag for the desktop common params, keyed by
    /// `(identity, session cookie)` so switching accounts or reassigning a profile never leaks
    /// another account's tier. Never cached while anonymous.
    vip: Mutex<HashMap<(String, String), u8>>,
    /// The identity currently seeded on `wire`, used alongside `ndus` to key `vip`.
    active_identity: Mutex<Option<String>>,
    /// The read cache: folder listings by `(account, path)` with their fetch time. Built by the ops
    /// layer rather than by a face so that **one** store answers both faces, one key rule governs
    /// both, and every write invalidates for both. Shared by handle because the window keeps a
    /// toggle that must reach the same store the listings are painted from.
    cache: std::sync::Arc<crate::cache::ListingCache>,
    /// Shared slot limiter across concurrent downloads and uploads on this [`Ops`] instance.
    transfer_pool: Arc<TransferPool>,
}

impl Ops {
    pub async fn new(paths: Paths, dump: Option<&std::path::Path>) -> Result<Self> {
        Self::with_endpoints(paths, crate::wire::endpoints::Endpoints::default(), dump).await
    }

    /// Construct against an explicit endpoint host. [`Self::new`] is the production path (the live
    /// host); this seam lets an integration test point the *same* ops layer at a mock server, so a
    /// face can be exercised offline without a second code path. Doc-hidden: a test seam, not a
    /// supported public API — the published surface stays [`Self::new`].
    #[doc(hidden)]
    pub async fn with_endpoints(
        paths: Paths,
        endpoints: crate::wire::endpoints::Endpoints,
        dump: Option<&std::path::Path>,
    ) -> Result<Self> {
        let wire = WireClient::new(endpoints, dump).await?;
        Ok(Self {
            session: Session::new(wire, paths.clone()),
            cache: std::sync::Arc::new(crate::cache::ListingCache::new(&paths, true)),
            paths,
            vip: Mutex::new(HashMap::new()),
            active_identity: Mutex::new(None),
            transfer_pool: Arc::new(TransferPool::new()),
        })
    }

    /// Resolve the default download directory for `account` (or the active profile) from the user
    /// config and declarative layers (`/etc/terabox/config.toml`, `defaults.toml`), returning
    /// `None` if neither the profile nor `[defaults]` names one.
    pub fn default_target_dir(&self, account: Option<&str>) -> Option<PathBuf> {
        let config = Config::load(&self.paths).ok()?;
        let profile = config
            .resolve(account)
            .ok()
            .map(|(name, _)| name.to_string());
        config.target_dir_for(profile.as_deref())
    }

    /// The store every face reads and writes. Public so the window's cache toggle reaches the same
    /// store the listings are painted from, and so a face can label an answer with its age — not so
    /// a face can decide what the cache is allowed to answer, which is [`Ops::cached_listing`] and
    /// [`Ops::cached_search`] doing that.
    pub fn cache(&self) -> std::sync::Arc<crate::cache::ListingCache> {
        self.cache.clone()
    }

    /// Drop the listings a write of ours made untrue, in both faces at once. The only invalidation
    /// available: another device's change is bounded by the fresh tier, and the served label says
    /// so. `folders` are the ones whose contents changed; `subtrees` are paths that moved away or
    /// vanished, whose own pictures and pictures-inside must not be served as if they were still
    /// there.
    fn invalidate_write(&self, account: &str, folders: &[String], subtrees: &[String]) {
        for folder in folders {
            self.cache.invalidate(account, folder);
        }
        for subtree in subtrees {
            self.cache.invalidate_subtree(account, subtree);
        }
    }

    /// The `vip` common-param value: the account's tier as the membership service reports it
    /// (`member_info.vip_level`/`is_vip`), best effort and cached. The server does not trust
    /// this number for entitlements — a client-claimed `vip=1` left a free account's
    /// `quantity_limit` at 20 (live-confirmed) — so this is honest mimicry of the logged-in
    /// account's vip_flag, not a lever.
    pub(crate) async fn vip_param(&self) -> u8 {
        let Some(ndus) = self.wire().cookie(SESSION_COOKIE) else {
            return 0;
        };
        let identity = self
            .active_identity
            .lock()
            .expect("active identity")
            .clone()
            .unwrap_or_default();
        let key = (identity, ndus);
        if let Some(vip) = self.vip.lock().expect("vip").get(&key).copied() {
            return vip;
        }
        let mut query = self.wire().endpoints.web_query();
        query.push(("method", "query".to_string()));
        let answer = self
            .wire()
            .get_json(self.wire().endpoints.membership(), &query)
            .await
            .ok();
        let vip = answer.as_ref().and_then(vip_flag_from).unwrap_or(0);
        self.vip.lock().expect("vip").insert(key, vip);
        vip
    }

    /// Recommended parallel file concurrency for `account` (or the active profile): `24` on
    /// premium accounts, `4` on free or unknown tiers. Best-effort and cached per session via
    /// [`Ops::vip_param`], so an unauthenticated or failing membership call falls back cleanly to
    /// [`DEFAULT_CONCURRENCY`].
    pub async fn default_concurrency(&self, account: Option<&str>) -> usize {
        let Ok(account) = self.resolve_account(account) else {
            return DEFAULT_CONCURRENCY;
        };
        if self.use_session(&account.email).is_err() {
            return DEFAULT_CONCURRENCY;
        }
        if self.vip_param().await > 0 {
            PREMIUM_CONCURRENCY
        } else {
            DEFAULT_CONCURRENCY
        }
    }

    /// A freshly minted dlink for one drive file — the retry path for a pull whose link died
    /// mid-flight. A CDN edge can go sick (live precedent: one edge timed out on every
    /// connection while a freshly minted link for the same file landed elsewhere and flew), and
    /// dlinks are cheap to re-mint compared to the bytes they gate.
    pub(crate) async fn drive_dlink(&self, path: &str) -> Result<String> {
        let mut query = self.wire().endpoints.web_query();
        query.push(("target", serde_json::json!([path]).to_string()));
        query.push(("dlink", "1".to_string()));
        query.push(("origin", "dlna".to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.filemetas(), &query)
            .await?;
        let info = value
            .get("info")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
            .ok_or(TeraBoxError::FileGone)?;
        if info.get("errno").and_then(|v| v.as_i64()) == Some(-9) {
            return Err(TeraBoxError::FileGone);
        }
        text(info, &["dlink"])
            .filter(|l| !l.is_empty())
            .ok_or_else(|| TeraBoxError::Server {
                errno: value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0),
                message: format!("{path}: filemetas answered no download link"),
            })
    }

    pub(crate) fn wire(&self) -> &crate::wire::WireClient {
        self.session.wire()
    }

    /// The install's `devuid`, minted and persisted on first use, for the paths that hold no
    /// account: an anonymous share read still has to present a device-shaped param on a machine with
    /// zero profiles registered. Every call that carries a session uses the profile's own id instead
    /// — see `resolve_account`.
    pub(crate) fn install_devuid(&self) -> Result<String> {
        let mut config = Config::load(&self.paths)?;
        let (id, fresh) = config.devuid_or_generate();
        if fresh {
            config.save(&self.paths)?;
        }
        Ok(id)
    }
}

/// The last segment of a drive path, or `None` for the root, which has no name of its own.
fn basename(dir: &str) -> Option<&str> {
    dir.trim_end_matches('/')
        .rsplit('/')
        .find(|segment| !segment.is_empty())
}

/// Same, but tolerating the stringly-typed numbers a share listing returns: `"size":"8067721"`,
/// `"isdir":"1"`. Parsing those with `as_u64` yields `None`, which would render every share entry as
/// zero-sized and anonymous rather than as an error.
pub(crate) fn number_lenient(value: &serde_json::Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|n| value.get(*n))
        .and_then(|v| match v {
            serde_json::Value::Number(_) => v.as_u64(),
            serde_json::Value::String(text) => text.parse().ok(),
            _ => None,
        })
}

/// The `target` list rides in a GET query, so each batch is bounded by both the backend's
/// item cap and the front end's URL ceiling. Live-confirmed:
/// - **Item count**: 100 targets return `errno 0`; 101 targets return HTTP 200 `{"errno":3}` with
///   no `info` array (matching `DELETE_BATCH`).
/// - **URL length**: 100 short paths (~7.9 KB URL) answer `errno 0`, while 200 (~15 KB) draw an
///   HTML `414 Request-URI Too Large`. A 6 KB budget on the percent-encoded `target` keeps the
///   whole URL well under the ~8 KB front-end ceiling even for long paths.
const TARGET_URL_BUDGET: usize = 6000;
const TARGET_MAX_ITEMS: usize = 100;

/// Percent-encoded length of a query value: unreserved bytes cost 1, everything else `%XX` (3).
/// Mirrors how `url`'s serializer encodes, which is what turns a path list into URL bytes.
fn encoded_len(s: &str) -> usize {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
                1
            } else {
                3
            }
        })
        .sum()
}

/// Group items into batches whose `target=["…",…]` JSON stays within [`TARGET_MAX_ITEMS`] items
/// and [`TARGET_URL_BUDGET`] percent-encoded bytes. Returns index groups into `items`, preserving
/// order, so callers map answers back by position. A single item longer than the byte budget still
/// gets its own batch — one over-long path costs that one file, not an infinite loop.
pub(crate) fn path_batches<T>(items: &[T], path_of: impl Fn(&T) -> &str) -> Vec<Vec<usize>> {
    let mut batches: Vec<Vec<usize>> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    // `used` tracks the encoded size of the JSON array built so far, brackets included.
    let mut used = 0usize;
    for (i, item) in items.iter().enumerate() {
        // Serialize the string as JSON so escaped quotes/backslashes are counted accurately, then
        // add `%2C` (3) when not the first element.
        let encoded_item = serde_json::to_string(path_of(item)).expect("string");
        let element = encoded_len(&encoded_item);
        let add = if current.is_empty() {
            6 + element // `[]` brackets (6) + first element
        } else {
            3 + element // comma + element
        };
        if !current.is_empty()
            && (current.len() >= TARGET_MAX_ITEMS || used + add > TARGET_URL_BUDGET)
        {
            batches.push(std::mem::take(&mut current));
            used = 6 + element; // fresh array: brackets + this element
        } else {
            used += add;
        }
        current.push(i);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

pub(crate) fn text(value: &serde_json::Value, names: &[&str]) -> Option<String> {
    names
        .iter()
        .find_map(|n| value.get(*n))
        .and_then(|v| match v {
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
}

pub(crate) fn number(value: &serde_json::Value, names: &[&str]) -> Option<u64> {
    names
        .iter()
        .find_map(|n| value.get(*n))
        .and_then(|v| v.as_u64())
}

fn quota_number(value: &serde_json::Value, names: &[&str]) -> Option<u64> {
    number(value, names)
}

/// TeraBox drive paths are absolute. A slashless argument is not "relative to root" — it matches
/// nothing and the API answers with an empty list, so that silence is closed here rather than left
/// to the caller. Normalising in core means every face gets it, not just the CLI. Collapses
/// redundant slashes, trailing slashes, and `.` / `..` segments so guards and cache keys agree.
fn drive_path(dir: &str) -> String {
    let mut parts = Vec::new();
    for seg in dir.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// True when `relative` is a non-empty relative path made solely of normal filename components
/// (no `.`, `..`, root `/`, Windows prefixes, backslashes, or NUL bytes).
pub(crate) fn is_safe_relative(relative: &str) -> bool {
    if relative.is_empty() || relative.contains('\\') || relative.contains('\0') {
        return false;
    }
    let mut has_normal = false;
    for comp in Path::new(relative).components() {
        match comp {
            Component::Normal(_) => has_normal = true,
            _ => return false,
        }
    }
    has_normal
}

/// Join `relative` onto `base`, refusing any path that could traverse outside `base`.
pub(crate) fn safe_join(base: &Path, relative: &str) -> Result<PathBuf> {
    if !is_safe_relative(relative) {
        return Err(TeraBoxError::Storage(format!(
            "refusing unsafe relative path: {relative}"
        )));
    }
    Ok(base.join(relative))
}

/// Map a non-zero `api/list` `errno` on an HTTP 200 payload into a typed `TeraBoxError`.
pub(crate) fn list_errno_error(dir: &str, errno: i64, value: &serde_json::Value) -> TeraBoxError {
    match errno {
        -9 => TeraBoxError::NoSuchPath(dir.to_string()),
        -6 => TeraBoxError::AuthExpired,
        _ => TeraBoxError::Server {
            errno,
            message: text(value, &["errmsg", "error_msg", "show_msg", "message"])
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| format!("{dir}: api/list refused (errno {errno})")),
        },
    }
}

/// Join a drive folder and a name into one path.
///
/// A function rather than `format!("{dir}/{name}")` because the root is `/`, and `/` joined to
/// `/a.txt` is `//a.txt` — a path the drive matches against nothing, so a collision check against it
/// finds no collision and an upload lands somewhere unspecified. Every path a push builds goes
/// through here.
fn drive_join(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{dir}/{name}")
    }
}

impl Entry {
    pub(crate) fn from_json(value: &serde_json::Value) -> Option<Entry> {
        let thumbs = value.get("thumbs");
        let thumb = thumbs
            .and_then(|t| text(t, &["url1", "icon", "url2", "url3"]))
            .filter(|s| !s.is_empty());
        let preview = thumbs
            .and_then(|t| text(t, &["url3", "url2", "url1", "icon"]))
            .filter(|s| !s.is_empty());
        Some(Entry {
            name: text(value, &["server_filename", "name"])?,
            path: text(value, &["path"]).unwrap_or_default(),
            is_dir: value
                .get("isdir")
                .or_else(|| value.get("is_dir"))
                .map(|v| v.as_i64().is_some_and(|n| n == 1) || v.as_bool().unwrap_or(false))
                .unwrap_or(false),
            size: number(value, &["size", "fs_size"]).unwrap_or(0),
            mtime: number(
                value,
                &["server_mtime", "server_ctime", "mtime", "createtime"],
            ),
            thumb,
            preview,
            md5: text(value, &["md5"]).filter(|s| !s.is_empty()),
            fs_id: number_lenient(value, &["fs_id"]),
        })
    }
}

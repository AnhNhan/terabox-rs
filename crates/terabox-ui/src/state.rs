//! The window's state: one `App` handle every component reads from context, and the single
//! drain task that turns the core progress stream into signal writes.
//!
//! Core emits `progress::Event` on a `Reporter` that is `Send + Sync`; dioxus signals are not
//! `Send`. The bridge is a channel: each operation's reporter remaps its per-run ids (ops
//! restarts them at 1 every run) onto a process-wide base and sends; one drain task batches
//! whatever arrived into a single signal write, so a folder of a thousand files cannot become
//! a thousand re-renders.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use dioxus_native::prelude::dioxus_vdom::spawn_forever;
use dioxus_native::prelude::*;
use terabox_core::CancellationToken;
use terabox_core::cache::ListingCache;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::{AccountStatus, Entry, Ops, ProfileInfo};
use terabox_core::progress::{Event, Reporter};
use terabox_core::transfer::Disposition;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::fmt;

static TOAST_ID: AtomicU64 = AtomicU64::new(1);
static OP_ID: AtomicU64 = AtomicU64::new(1);
/// Ids are handed out per run by core, starting at 1; each run gets a base far above any
/// plausible file count so two concurrent runs can never collide in one row list.
static OP_BASE: AtomicU64 = AtomicU64::new(1 << 32);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View {
    Drive,
    Trash,
    Share,
    Transfers,
    Accounts,
    Settings,
}

impl View {
    pub fn title(self) -> &'static str {
        match self {
            View::Drive => "Drive",
            View::Trash => "Trash",
            View::Share => "Shares",
            View::Transfers => "Transfers",
            View::Accounts => "Accounts",
            View::Settings => "Settings",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Error,
    #[allow(dead_code)]
    Info,
}

#[derive(Clone, PartialEq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub title: String,
    pub text: Option<String>,
    pub action: Option<(&'static str, View)>,
}

#[derive(Clone, PartialEq)]
pub enum RowStatus {
    Active,
    Done,
    Failed(String),
    /// Stopped by the user, not lost: the bytes received so far are kept and resumable. Its own
    /// status because rendering it as `Failed` would blame the service for a choice the user made.
    Cancelled,
}

#[derive(Clone, PartialEq)]
pub struct TransferRow {
    pub id: u64,
    pub path: String,
    pub size: Option<u64>,
    pub received: u64,
    pub resumed_from: u64,
    pub status: RowStatus,
    /// Bytes per second over the recent rolling window, computed at rate-update cadence (2 Hz).
    pub speed: f64,
    /// Estimated remaining seconds over the recent rolling window, updated at 2 Hz.
    pub eta_secs: Option<f64>,
    pub last_rate_at: Option<Instant>,
    pub samples: std::collections::VecDeque<(Instant, u64)>,
    pub note: Option<String>,
}

/// One cell in [`OpRun::slots`]. Active rows hold their cell steady, and finished files linger
/// briefly in `Cooling` so the next incoming file recycles the cell in place without blank holes
/// or jumping rows.
#[derive(Clone, PartialEq)]
pub enum SlotEntry {
    Active {
        row_id: u64,
    },
    Cooling {
        since: Instant,
        path: String,
        bytes: u64,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OpKind {
    Pull,
    Push,
    SharePull,
}

impl OpKind {
    pub fn word(self) -> &'static str {
        match self {
            OpKind::Pull => "download",
            OpKind::Push => "upload",
            OpKind::SharePull => "share download",
        }
    }
}

pub const ACTIVE_PREVIEW_STRIDE: usize = 5;
pub const MAX_ACTIVE_PREVIEWS: usize = 16;

#[derive(Clone, PartialEq)]
pub struct OpRun {
    pub id: u64,
    pub label: String,
    pub kind: OpKind,
    /// Requested file concurrency for this op, used to report the shared pool's slot budget.
    pub concurrency: usize,
    pub started_at: Instant,
    pub rows: Vec<TransferRow>,
    /// Visual slot cells rendered in the multi-column active grid (active files + briefly cooling
    /// completions waiting to be recycled in place).
    pub slots: Vec<SlotEntry>,
    /// Aggregate bytes-per-second over the rolling window (including completed rows), updated at 2 Hz.
    pub speed: f64,
    /// Cumulative average aggregate throughput since `started_at`, updated at 2 Hz.
    pub avg_speed: f64,
    /// Estimated remaining seconds when totals are final, updated at 2 Hz alongside `speed`.
    pub eta_secs: Option<f64>,
    pub last_rate_at: Option<Instant>,
    pub samples: std::collections::VecDeque<(Instant, u64)>,
    /// Failures with no row of their own (the walk itself refused something).
    pub failures: Vec<(String, String)>,
    pub planned: Option<(usize, u64)>,
    pub walk_done: bool,
    pub destination: Option<String>,
    pub folder: bool,
    pub notes: Vec<String>,
    /// Sampled local image paths (every 5th finished image, FIFO-capped at [`MAX_ACTIVE_PREVIEWS`])
    /// shown in the live filmstrip above the finished-count footer.
    pub preview_paths: std::collections::VecDeque<String>,
    /// Count of completed local images seen in this run, driving stride sampling.
    pub done_image_count: usize,
}

impl OpRun {
    pub fn active_rows(&self) -> usize {
        self.rows
            .iter()
            .filter(|r| matches!(r.status, RowStatus::Active))
            .count()
    }

    pub fn done_rows(&self) -> usize {
        // Settled means arrived or failed — a cancelled file is neither, and counting it would
        // let "n/m files" claim a delivery that never happened (the CLI's Machine agrees).
        self.rows
            .iter()
            .filter(|r| matches!(r.status, RowStatus::Done | RowStatus::Failed(_)))
            .count()
    }

    pub fn received(&self) -> u64 {
        self.rows.iter().map(|r| r.received).sum()
    }

    /// Bytes moved over the network in this run (excluding resumed / already-complete bytes),
    /// used for speed averaging so scanning already-downloaded files never spikes speed or ETA.
    pub fn transferred(&self) -> u64 {
        self.rows
            .iter()
            .map(|r| r.received.saturating_sub(r.resumed_from))
            .sum()
    }

    /// Total bytes: authoritative when `planned` is known; otherwise only when every row's size
    /// is known (and non-empty).
    pub fn total_bytes(&self) -> Option<u64> {
        if let Some((_, bytes)) = self.planned {
            return Some(bytes);
        }
        if self.rows.is_empty() {
            return None;
        }
        self.rows
            .iter()
            .try_fold(0u64, |acc, r| r.size.map(|s| acc + s))
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// File totals: `Planned` is authoritative once seen; otherwise rows are counted only
    /// after the walk ended, exactly as the CLI renders them.
    pub fn file_totals(&self) -> Option<(usize, usize)> {
        if let Some((files, _)) = self.planned {
            Some((self.done_rows().min(files), files))
        } else if self.walk_done {
            Some((self.done_rows(), self.rows.len()))
        } else {
            None
        }
    }

    pub fn record_preview(&mut self, path: &str) {
        if !crate::thumbs::is_local_image(path) {
            return;
        }
        let idx = self.done_image_count;
        self.done_image_count += 1;
        if idx.is_multiple_of(ACTIVE_PREVIEW_STRIDE)
            && !self.preview_paths.iter().any(|p| p == path)
        {
            self.preview_paths.push_back(path.to_string());
            while self.preview_paths.len() > MAX_ACTIVE_PREVIEWS {
                self.preview_paths.pop_front();
            }
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum RetrySpec {
    Pull {
        source: String,
        is_share: bool,
        recursive: bool,
        to: std::path::PathBuf,
        force: bool,
        allow_root: bool,
        concurrency: usize,
        spans: usize,
        keep_copy: bool,
        save_to: Option<String>,
    },
    Invoker {
        browser_id: String,
        seq: String,
        to: std::path::PathBuf,
        concurrency: usize,
        spans: usize,
    },
    Push {
        sources: Vec<std::path::PathBuf>,
        to: String,
        force: bool,
    },
}

pub const MAX_HISTORY_FILES: usize = 200;
pub const MAX_HISTORY_THUMBS: usize = 12;

#[derive(Clone, PartialEq)]
pub struct RunSummary {
    pub id: u64,
    pub title: String,
    pub ok: bool,
    pub files: usize,
    pub bytes: u64,
    pub failures: Vec<(String, String)>,
    pub at: SystemTime,
    pub detail: String,
    /// The local folder a pull wrote into — `None` for a push, whose destination is a drive
    /// path no local opener can open. What lets a finished run offer "Open folder".
    pub local_dest: Option<String>,
    /// Up to [`MAX_HISTORY_THUMBS`] local image paths sampled from this run for the horizontal
    /// preview strip in history.
    pub thumb_paths: Vec<String>,
    /// Capped tail of finished local `(path, bytes)` entries for inspecting finished files from history.
    pub done_files: Vec<(String, u64)>,
    /// Parameters to re-run a failed or partial transfer directly from history.
    pub retry: Option<RetrySpec>,
}

#[derive(Clone, Default, PartialEq)]
pub struct TransferState {
    pub ops: Vec<OpRun>,
    pub history: Vec<RunSummary>,
    /// Network bytes already moved by runs that completed during the current active batch,
    /// keeping global rolling/average speed monotonic until all active runs finish.
    pub completed_transferred: u64,
    pub batch_started_at: Option<Instant>,
    pub global_samples: std::collections::VecDeque<(Instant, u64)>,
    pub global_speed: f64,
    pub global_avg_speed: f64,
    pub global_eta_secs: Option<f64>,
    pub global_speed_history: std::collections::VecDeque<f64>,
    pub last_global_rate_at: Option<Instant>,
}

impl TransferState {
    pub fn active_slots(&self) -> usize {
        self.ops.iter().map(|o| o.active_rows()).sum()
    }

    /// Global transfer slot budget across active operations (matching core's `TransferPool`).
    pub fn slot_budget(&self) -> usize {
        self.ops
            .iter()
            .map(|o| o.concurrency.max(1))
            .max()
            .unwrap_or(0)
    }

    pub fn global_transferred(&self) -> u64 {
        self.completed_transferred + self.ops.iter().map(|o| o.transferred()).sum::<u64>()
    }

    pub fn global_received(&self) -> u64 {
        self.ops.iter().map(|o| o.received()).sum()
    }

    pub fn global_done_files(&self) -> usize {
        self.ops.iter().map(|o| o.done_rows()).sum()
    }

    pub fn global_file_totals(&self) -> Option<(usize, usize)> {
        if self.ops.is_empty() {
            return None;
        }
        let mut done = 0usize;
        let mut total = 0usize;
        for op in &self.ops {
            let (d, t) = op.file_totals()?;
            done += d;
            total += t;
        }
        Some((done, total))
    }

    pub fn global_total_bytes(&self) -> Option<u64> {
        if self.ops.is_empty() {
            return None;
        }
        self.ops.iter().try_fold(0u64, |acc, op| {
            let known_total = !op.folder || op.walk_done || op.planned.is_some();
            if !known_total {
                return None;
            }
            op.total_bytes().map(|t| acc + t)
        })
    }
}

#[derive(Clone, Default)]
pub struct AccountState {
    pub profiles: Vec<ProfileInfo>,
    pub status: Option<AccountStatus>,
    pub error: Option<String>,
    pub loading: bool,
}

/// Every parameterised or destructive action opens one of these; the host renders whichever
/// is set, and Escape or the overlay closes it.
#[derive(Clone, PartialEq)]
pub struct PreviewItem {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime: Option<u64>,
    pub preview_url: String,
    pub is_video: bool,
    pub share_link: Option<String>,
}

/// Pure step helper for Preview lightbox navigation (clamps to `0..len`, no wrap-around).
pub(crate) fn preview_step_index(index: usize, len: usize, delta: isize) -> usize {
    if len == 0 {
        return 0;
    }
    let last = (len - 1) as isize;
    (index as isize + delta).clamp(0, last) as usize
}

#[derive(Clone, PartialEq)]
pub enum Modal {
    None,
    Download {
        title: String,
        source: String,
        is_dir: bool,
        is_share: bool,
    },
    Upload {
        files: Vec<String>,
        to: String,
    },
    ShareCreate {
        paths: Vec<String>,
    },
    Delete {
        paths: Vec<String>,
    },
    NewFolder {
        parent: String,
    },
    Rename {
        path: String,
    },
    Move {
        paths: Vec<String>,
    },
    Copy {
        paths: Vec<String>,
    },
    Clean,
    ShareResult {
        link: String,
        password: Option<String>,
        expires_at: Option<u64>,
    },
    Logout {
        profile: String,
    },
    Preview {
        items: Vec<PreviewItem>,
        index: usize,
    },
    Dupes {
        dir: String,
        entries: Vec<Entry>,
    },
    ShareSave {
        title: String,
        link: String,
    },
    TrashDelete {
        fs_ids: Vec<u64>,
        names: Vec<String>,
    },
    TrashClear,
    ShareCancel {
        share_ids: Vec<u64>,
        names: Vec<String>,
    },
}

pub struct UiEvent {
    pub op: u64,
    pub event: Event,
}

/// The handle every component reads from context. Signals are `Copy`, the sender is cheap to
/// clone, so the whole handle travels by value.
#[derive(Clone)]
pub struct App {
    pub ops: Signal<Option<Arc<Ops>>>,
    pub boot_error: Signal<Option<String>>,
    pub view: Signal<View>,
    pub toasts: Signal<Vec<Toast>>,
    pub account: Signal<AccountState>,
    pub transfers: Signal<TransferState>,
    pub modal: Signal<Modal>,
    /// A share link the person did not type: the one the launcher passed as `%U`, or the one a
    /// second activation handed over. Set by [`App::open_link`] and consumed by the Share view,
    /// which is the only place that knows how to read a share — this says which share to read next,
    /// not what a share means.
    pub pending_link: Signal<Option<String>>,
    /// A web-to-desktop transfer ticket (`terabox://transfer/?browserid=…&seq=…`) waiting for
    /// `ops` to finish booting before starting in Transfers.
    pub pending_invoker: Signal<Option<(String, String)>>,
    /// Bumped to make the drive listing reload (after a delete, an upload, a sign-in).
    pub drive_epoch: Signal<u64>,
    /// Current folder in the Drive view, persisted across view switches.
    pub drive_path: Signal<String>,
    /// Browser-style folder navigation history `(stack, cursor)` for mouse Back/Forward buttons.
    pub drive_history: Signal<(Vec<String>, usize)>,
    /// Set by the drive's Refresh action to mean *ask the drive, whatever the store holds* — the
    /// one user gesture that overrides the no-ask tier. Consumed (cleared) by the listing resource,
    /// so a later navigation is not silently forced too.
    pub drive_force: Signal<bool>,
    /// Bumped to make the unfinished-transfer inventory reload.
    pub inv_epoch: Signal<u64>,
    /// Bumped to make the recycle-bin view reload.
    pub trash_epoch: Signal<u64>,
    /// Bumped to make the created-shares list reload.
    pub share_epoch: Signal<u64>,
    /// Layout scale (root font-size multiplier), persisted in `ui.toml`.
    pub scale: Signal<f32>,
    /// Whether drive listings may be kept, and shown for their age: the toggle over a store that
    /// now defaults on. Off removes the encrypted file; the keyring gate still means no keyring,
    /// no disk copy.
    pub cache_enabled: Signal<bool>,
    /// Persisted UI preferences (`ui.toml`), including transfer defaults.
    pub prefs: Signal<crate::prefs::Prefs>,
    /// The store, once boot has an `Ops` to take it from. A handle, not an owner: the cache belongs
    /// to core so the CLI's file, this toggle and every listing write meet at one store.
    pub cache: Signal<Option<Arc<ListingCache>>>,
    /// Stop signals of the running ops, keyed by op id. Not a signal: a `CancellationToken` is
    /// not `PartialEq`, and nothing re-renders on the map itself — the Cancel button reads it
    /// at click time, and `finish_op` retires the entry with the run.
    pub cancel_tokens: Arc<Mutex<HashMap<u64, CancellationToken>>>,
    /// In-memory cache of fetched thumbnail/preview data URIs keyed by source URL.
    pub thumbs: Signal<HashMap<String, String>>,
    /// URLs currently being fetched so we never issue duplicate thumbnail requests.
    pub thumb_inflight: Arc<Mutex<HashSet<String>>>,
    /// Up to 4 thumbnail URLs discovered per folder path for 2×2 folder collages in Grid view.
    pub folder_thumbs: Signal<HashMap<String, Vec<String>>>,
    /// Folder paths currently being peeked for collage thumbnails.
    pub folder_thumb_inflight: Arc<Mutex<HashSet<String>>>,
    /// Recent accepted renames `(from, to, recorded_at)` so clicks on stale pre-rename rows or
    /// immediate navigation into the renamed target avoid async-rename limbo.
    pub recent_renames: Arc<Mutex<Vec<(String, String, Instant)>>>,
    /// Whether the native OS window is currently in borderless fullscreen (`F11`).
    pub os_fullscreen: Signal<bool>,
    pub tx: UnboundedSender<UiEvent>,
}

impl App {
    pub const MAX_THUMBS: usize = 1024;
    const RECENT_RENAME_TTL: Duration = Duration::from_secs(30);

    /// Rewrite `path` if it equals `from` or sits inside `from/`, preserving any child segments.
    pub(crate) fn rewrite_prefix(path: &str, from: &str, to: &str) -> Option<String> {
        if path == from {
            return Some(to.to_string());
        }
        let prefix = if from == "/" {
            "/".to_string()
        } else {
            format!("{from}/")
        };
        path.strip_prefix(&prefix).map(|rest| {
            if to == "/" {
                format!("/{rest}")
            } else {
                format!("{to}/{rest}")
            }
        })
    }

    fn active_renames(&self, now: Instant) -> Vec<(String, String)> {
        let mut guard = self.recent_renames.lock().expect("recent renames");
        guard.retain(|(_, _, at)| now.duration_since(*at) < Self::RECENT_RENAME_TTL);
        guard
            .iter()
            .map(|(from, to, _)| (from.clone(), to.clone()))
            .collect()
    }

    pub(crate) fn apply_renames(renames: &[(String, String)], path: &str) -> String {
        let mut cur = path.to_string();
        for (from, to) in renames {
            if let Some(next) = Self::rewrite_prefix(&cur, from, to) {
                cur = next;
            }
        }
        cur
    }

    pub fn resolve_recent_rename(&self, path: &str) -> String {
        let active = self.active_renames(Instant::now());
        Self::apply_renames(&active, path)
    }

    pub fn is_recently_renamed_target(&self, dir: &str) -> bool {
        self.active_renames(Instant::now())
            .into_iter()
            .any(|(_, to)| dir == to || dir.starts_with(&format!("{to}/")))
    }

    pub fn is_recently_renamed_parent(&self, dir: &str) -> bool {
        self.active_renames(Instant::now())
            .into_iter()
            .any(|(from, _)| fmt::parent(&from) == dir)
    }

    pub fn ops(&self) -> Option<Arc<Ops>> {
        self.ops.peek().clone()
    }

    pub fn insert_thumb_map(map: &mut HashMap<String, String>, url: String, uri: String) {
        if map.len() >= Self::MAX_THUMBS && !map.contains_key(&url) {
            let drop_n = (map.len() / 4).max(1);
            let victims: Vec<String> = map.keys().take(drop_n).cloned().collect();
            for k in victims {
                map.remove(&k);
            }
        }
        map.insert(url, uri);
    }

    pub fn insert_thumb(&self, url: String, uri: String) {
        let mut thumbs = self.thumbs;
        let mut map = thumbs.write();
        Self::insert_thumb_map(&mut map, url, uri);
    }

    pub fn clear_thumb_caches(&self) {
        let mut thumbs = self.thumbs;
        thumbs.write().clear();
        let mut folder_thumbs = self.folder_thumbs;
        folder_thumbs.write().clear();
    }

    /// Take a link that arrived from outside the window and move to the view that reads it. The
    /// link is left for the Share view to consume rather than resolved here: resolving owns a
    /// listing, a password field and an error shape, and none of that belongs to the hand-off.
    pub fn open_link(&mut self, link: String) {
        self.pending_link.set(Some(link));
        self.view.set(View::Share);
    }

    /// Take a `terabox://transfer/?browserid=…&seq=…` invoker ticket that arrived from outside the
    /// window, switch to Transfers, and either start the download immediately or stage it until
    /// `ops` finishes booting.
    pub fn open_invoker(&mut self, browser_id: String, seq: String) {
        self.view.set(View::Transfers);
        if self.ops().is_some() {
            crate::opsx::download_invoker(self, browser_id, seq);
        } else {
            self.pending_invoker.set(Some((browser_id, seq)));
        }
    }

    /// A link-shaped argument with nothing readable in it. Said out loud because the alternative is
    /// a launcher that appears to do nothing at all.
    pub fn reject_link(&self, token: String) {
        self.toast(ToastKind::Error, "That is not a TeraBox link", Some(token));
    }

    pub fn tier_concurrency(&self) -> usize {
        let acct = self.account.peek();
        let tier = acct.status.as_ref().map(|s| s.tier.as_str()).unwrap_or("");
        terabox_core::ops::default_concurrency_for_tier(tier)
    }

    pub fn default_concurrency(&self) -> usize {
        if let Some(n) = self.prefs.peek().concurrency {
            return n.clamp(1, 64);
        }
        self.tier_concurrency()
    }

    pub fn default_spans(&self) -> usize {
        self.prefs
            .peek()
            .spans
            .map(|n| n.clamp(1, 16))
            .unwrap_or(terabox_core::ops::DEFAULT_SPANS)
    }

    pub fn toast(&self, kind: ToastKind, title: impl Into<String>, text: Option<String>) {
        self.toast_action(kind, title, text, None);
    }

    pub fn ok(&self, title: impl Into<String>, text: impl Into<String>) {
        self.toast(ToastKind::Success, title, Some(text.into()));
    }

    pub fn toast_action(
        &self,
        kind: ToastKind,
        title: impl Into<String>,
        text: Option<String>,
        action: Option<(&'static str, View)>,
    ) {
        let id = TOAST_ID.fetch_add(1, Ordering::Relaxed);
        let toast = Toast {
            id,
            kind,
            title: title.into(),
            text,
            action,
        };
        let mut toasts = self.toasts;
        toasts.write().push(toast);
        // Errors linger longer: they carry the next step, and a hint that vanishes in four
        // seconds is a hint nobody read.
        let life = if kind == ToastKind::Error { 10 } else { 6 };
        let mut app = self.clone();
        // The timer must outlive whatever scope raised the toast — a toast from a modal that
        // closes on the same click would otherwise never expire.
        spawn_forever(async move {
            tokio::time::sleep(Duration::from_secs(life)).await;
            app.toasts.write().retain(|t| t.id != id);
        });
    }

    /// Render a core failure the way the taxonomy intends: its own words, its own hint, and
    /// an action when the next step is "sign in".
    pub fn fail(&self, e: &TeraBoxError) {
        let auth = matches!(
            e,
            TeraBoxError::AuthRequired
                | TeraBoxError::NoActiveAccount(_)
                | TeraBoxError::AuthExpired
        );
        let title = match e {
            TeraBoxError::AuthRequired | TeraBoxError::NoActiveAccount(_) => {
                "No active account".to_string()
            }
            TeraBoxError::AuthExpired => "Session expired".to_string(),
            _ => e.to_string(),
        };
        let text = e.hint().map(str::to_string);
        let action = auth.then_some(("Sign in", View::Accounts));
        self.toast_action(ToastKind::Error, title, text, action);
    }

    pub fn bump_drive(&self) {
        let mut epoch = self.drive_epoch;
        *epoch.write() += 1;
    }

    pub fn bump_trash(&self) {
        let mut epoch = self.trash_epoch;
        *epoch.write() += 1;
    }

    pub fn bump_shares(&self) {
        let mut epoch = self.share_epoch;
        *epoch.write() += 1;
    }

    /// Navigate to a drive folder and push it onto the Back/Forward history stack.
    pub fn navigate_drive(&self, next: String) {
        let next = self.resolve_recent_rename(&next);
        if *self.drive_path.peek() == next {
            return;
        }
        let mut hist = self.drive_history;
        {
            let mut h = hist.write();
            let keep = h.1 + 1;
            h.0.truncate(keep);
            h.0.push(next.clone());
            h.1 = h.0.len() - 1;
        }
        let mut path = self.drive_path;
        path.set(next.clone());
        self.save_last_drive_path(&next);
    }

    pub fn drive_back(&self) -> bool {
        let mut hist = self.drive_history;
        let target = {
            let mut h = hist.write();
            if h.1 == 0 {
                return false;
            }
            h.1 -= 1;
            h.0[h.1].clone()
        };
        let mut path = self.drive_path;
        path.set(target.clone());
        self.save_last_drive_path(&target);
        true
    }

    pub fn drive_forward(&self) -> bool {
        let mut hist = self.drive_history;
        let target = {
            let mut h = hist.write();
            if h.1 + 1 >= h.0.len() {
                return false;
            }
            h.1 += 1;
            h.0[h.1].clone()
        };
        let mut path = self.drive_path;
        path.set(target.clone());
        self.save_last_drive_path(&target);
        true
    }

    /// Reset Back/Forward history and point the Drive view at `profile`'s saved folder (or `"/"`).
    pub fn reset_drive_for_profile(&self, profile: &str) {
        let target = self.prefs.peek().last_drive_path_for(profile);
        let mut hist = self.drive_history;
        hist.set((vec![target.clone()], 0));
        let mut path = self.drive_path;
        path.set(target);
    }

    pub fn can_drive_back(&self) -> bool {
        self.drive_history.read().1 > 0
    }

    pub fn can_drive_forward(&self) -> bool {
        let h = self.drive_history.read();
        h.1 + 1 < h.0.len()
    }

    /// The drive's Refresh action: a live ask, overriding the tier that would otherwise answer from
    /// the store. Named for what it does — force the ask — rather than a second flavour of "bump",
    /// because the difference is the point: one reloads the picture, this one dials the server.
    pub fn refresh_drive_live(&self) {
        let mut force = self.drive_force;
        force.set(true);
        self.bump_drive();
    }

    /// Ask one running op to stop. The engine keeps every byte already on disk and closes the
    /// run through its own `Cancelled` result — this method only signals; it never touches rows.
    pub fn cancel(&self, op: u64) {
        if let Some(token) = self.cancel_tokens.lock().expect("cancel tokens").get(&op) {
            token.cancel();
        }
    }

    /// Ask every running op to stop, preserving partials on disk for resume.
    pub fn cancel_all(&self) {
        let tokens: Vec<CancellationToken> = self
            .cancel_tokens
            .lock()
            .expect("cancel tokens")
            .values()
            .cloned()
            .collect();
        for token in tokens {
            token.cancel();
        }
    }

    /// The drive delete/rename/mkdir/move is asynchronous server-side, so an immediate re-list
    /// can still return the pre-mutation folder — and `Ops::list` caches that stale picture as
    /// fresh (10 min). Both bumps therefore force a live ask so the delayed re-list bypasses
    /// whatever the optimistic first ask just cached.
    pub fn bump_drive_after_delete(&self) {
        self.refresh_drive_live();
        let folder = self.drive_path.peek().clone();
        let app = self.clone();
        spawn_forever(async move {
            for delay_ms in [1000u64, 2500] {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                if *app.drive_path.peek() != folder {
                    return;
                }
                app.refresh_drive_live();
            }
        });
    }

    /// Record a rename (`from` → `to`), rewrite active navigation state so opening either path
    /// lands cleanly, and poll `parent` uncached until the async rename settles without caching a
    /// stale pre-rename parent listing.
    pub fn bump_drive_until_renamed(&self, from: String, to: String) {
        {
            let now = Instant::now();
            let mut renames = self.recent_renames.lock().expect("recent renames");
            renames.retain(|(_, _, at)| now.duration_since(*at) < Self::RECENT_RENAME_TTL);
            renames.push((from.clone(), to.clone(), now));
        }
        {
            let mut hist = self.drive_history;
            let mut h = hist.write();
            for entry in &mut h.0 {
                if let Some(updated) = Self::rewrite_prefix(entry, &from, &to) {
                    *entry = updated;
                }
            }
        }
        let cur_path = self.drive_path.peek().clone();
        if let Some(updated) = Self::rewrite_prefix(&cur_path, &from, &to) {
            let mut path = self.drive_path;
            path.set(updated);
        }
        {
            self.folder_thumb_inflight
                .lock()
                .expect("folder thumb inflight")
                .remove(&from);
            let mut ft = self.folder_thumbs;
            let mut map = ft.write();
            if let Some(urls) = map.remove(&from) {
                map.insert(to.clone(), urls);
            }
        }
        let parent = fmt::parent(&from);
        let app = self.clone();
        spawn_forever(async move {
            for delay_ms in [0u64, 300, 600, 1200, 2000, 3000, 4500, 6000] {
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                let Some(ops) = app.ops() else { return };
                if let Ok(entries) = ops.list_uncached(None, &parent, 1000).await {
                    let settled = !entries.iter().any(|e| e.path == from)
                        && entries.iter().any(|e| e.path == to);
                    if settled {
                        if *app.drive_path.peek() == parent {
                            app.refresh_drive_live();
                        } else if entries.len() < 1000 {
                            let _ = ops.record_listing(None, &parent, &entries);
                        }
                        return;
                    }
                }
            }
            if *app.drive_path.peek() == parent {
                app.refresh_drive_live();
            }
        });
    }

    /// Refresh the current drive folder after deleting `gone` paths, retrying with backoff
    /// until the server's async delete task removes them from the listing (up to ~16 s) or
    /// the user navigates away. Stops immediately once every deleted path has vanished.
    pub fn bump_drive_until_gone(&self, gone: Vec<String>) {
        self.refresh_drive_live();
        if gone.is_empty() {
            return;
        }
        let target_dir = self.drive_path.peek().clone();
        let app = self.clone();
        spawn_forever(async move {
            for delay_ms in [1000u64, 2000, 3000, 4000, 6000] {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                if *app.drive_path.peek() != target_dir {
                    return;
                }
                if let Some(ops) = app.ops()
                    && let Ok(Some(served)) = ops.cached_listing(None, &target_dir)
                    && !served.entries.iter().any(|e| gone.contains(&e.path))
                {
                    return;
                }
                app.refresh_drive_live();
            }
        });
    }

    pub fn set_scale(&self, v: f32) {
        let v = v.clamp(0.9, 1.6);
        let mut scale = self.scale;
        scale.set(v);
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.scale = Some(v);
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn reset_scale(&self, hidpi: f32) {
        let v = crate::prefs::default_scale(hidpi);
        let mut scale = self.scale;
        scale.set(v);
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.scale = None;
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_cache_enabled(&self, on: bool) {
        let mut sig = self.cache_enabled;
        sig.set(on);
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.cache_listings = on;
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
        if let Some(cache) = self.cache.peek().clone() {
            cache.set_enabled(on);
        }
    }

    pub fn set_download_dir(&self, dir: Option<String>) {
        let clean = dir.and_then(|s| {
            let t = s.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        });
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.download_dir = clean;
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_concurrency(&self, n: Option<usize>) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.concurrency = n.map(|v| v.clamp(1, 64));
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_spans(&self, n: Option<usize>) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.spans = n.map(|v| v.clamp(1, 16));
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_wire_dump(&self, on: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.wire_dump = on;
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_invoker_handover(&self, on: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        prefs.invoker_handover = on;
        crate::prefs::save(&prefs);
        prefs_sig.set(prefs);
    }

    pub fn set_drive_view_mode(&self, mode: &str) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.drive_view_mode != mode {
            prefs.drive_view_mode = mode.to_string();
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_drive_tile_size(&self, size: u32) {
        let clamped = size.clamp(96, 320);
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.drive_tile_size != clamped {
            prefs.drive_tile_size = clamped;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_drive_sort(&self, key: &str, desc: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.drive_sort_key != key || prefs.drive_sort_desc != desc {
            prefs.drive_sort_key = key.to_string();
            prefs.drive_sort_desc = desc;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_drive_natural_sort(&self, natural: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.drive_natural_sort != natural {
            prefs.drive_natural_sort = natural;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn save_last_drive_path(&self, path: &str) {
        if !path.starts_with('/') {
            return;
        }
        let profile = self.active_profile();
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.last_drive_path.get(&profile).map(String::as_str) != Some(path) {
            prefs.last_drive_path.insert(profile, path.to_string());
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_preview_retain_view(&self, retain: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.preview_retain_view != retain {
            prefs.preview_retain_view = retain;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_preview_expanded(&self, expanded: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.preview_expanded != expanded {
            prefs.preview_expanded = expanded;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_preview_full_res(&self, full_res: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.preview_full_res != full_res {
            prefs.preview_full_res = full_res;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_preview_exif_detailed(&self, detailed: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.preview_exif_detailed != detailed {
            prefs.preview_exif_detailed = detailed;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    pub fn set_preview_filmstrip(&self, show: bool) {
        let mut prefs_sig = self.prefs;
        let mut prefs = prefs_sig.peek().clone();
        if prefs.preview_filmstrip != show {
            prefs.preview_filmstrip = show;
            crate::prefs::save(&prefs);
            prefs_sig.set(prefs);
        }
    }

    /// Jump the open Preview lightbox to a specific sibling index.
    pub fn preview_goto(&self, target: usize) {
        let mut modal = self.modal;
        let next = match &*modal.peek() {
            Modal::Preview { items, index } if !items.is_empty() => {
                let clamped = target.min(items.len() - 1);
                if clamped == *index {
                    return;
                }
                Some(Modal::Preview {
                    items: items.clone(),
                    index: clamped,
                })
            }
            _ => None,
        };
        if let Some(m) = next {
            modal.set(m);
        }
    }

    /// Step the open Preview lightbox to the previous/next sibling without wrapping.
    pub fn preview_step(&self, delta: isize) {
        let mut modal = self.modal;
        let next = match &*modal.peek() {
            Modal::Preview { items, index } if !items.is_empty() => {
                let target = preview_step_index(*index, items.len(), delta);
                if target == *index {
                    return;
                }
                Some(Modal::Preview {
                    items: items.clone(),
                    index: target,
                })
            }
            _ => None,
        };
        if let Some(m) = next {
            modal.set(m);
        }
    }

    /// Active profile name, used to scope on-disk folder thumbnail cache entries.
    pub fn active_profile(&self) -> String {
        self.account
            .read()
            .status
            .as_ref()
            .map(|s| s.profile.clone())
            .unwrap_or_else(|| "default".to_string())
    }

    /// Reload profiles and the active account's status. Listing is local (works offline);
    /// the status call is the one that can fail, and its failure is reported, not fatal.
    pub fn refresh_account(&self) {
        let Some(ops) = self.ops() else { return };
        let mut app = self.clone();
        let mut account = self.account;
        account.write().loading = true;
        spawn_forever(async move {
            let profiles = ops.auth_list().unwrap_or_default();
            let (status, error) = match ops.auth_status(None).await {
                Ok(s) => (Some(s), None),
                Err(e @ (TeraBoxError::AuthRequired | TeraBoxError::NoActiveAccount(_))) => {
                    let _ = e;
                    (None, None)
                }
                Err(e) => (None, Some(e.to_string())),
            };
            app.account.set(AccountState {
                profiles,
                status,
                error,
                loading: false,
            });
        });
    }

    /// Open a run in the transfer store and build its reporter. The closure only sends —
    /// it never touches a signal, because core calls it from whatever thread moves bytes.
    pub fn start_op(
        &self,
        label: impl Into<String>,
        kind: OpKind,
        concurrency: usize,
        folder: bool,
    ) -> (u64, Reporter) {
        let id = OP_ID.fetch_add(1, Ordering::Relaxed);
        let base = OP_BASE.fetch_add(1 << 32, Ordering::Relaxed);
        let now = Instant::now();
        let mut transfers = self.transfers;
        {
            let mut st = transfers.write();
            if st.ops.is_empty() {
                st.completed_transferred = 0;
                st.batch_started_at = Some(now);
                st.global_samples.clear();
                st.global_samples.push_back((now, 0));
                st.global_speed = 0.0;
                st.global_avg_speed = 0.0;
                st.global_eta_secs = None;
                st.global_speed_history.clear();
                st.last_global_rate_at = None;
            } else {
                st.last_global_rate_at = None;
            }
            let mut samples = std::collections::VecDeque::new();
            samples.push_back((now, 0));
            st.ops.push(OpRun {
                id,
                label: label.into(),
                kind,
                concurrency: concurrency.max(1),
                started_at: now,
                rows: Vec::new(),
                slots: Vec::new(),
                speed: 0.0,
                avg_speed: 0.0,
                eta_secs: None,
                last_rate_at: None,
                samples,
                failures: Vec::new(),
                planned: None,
                walk_done: false,
                destination: None,
                folder,
                notes: Vec::new(),
                preview_paths: std::collections::VecDeque::new(),
                done_image_count: 0,
            });
        }
        let tx = self.tx.clone();
        let reporter: Reporter = Arc::new(move |event| {
            let event = match event {
                Event::Started {
                    id,
                    path,
                    size,
                    resumed_from,
                } => Event::Started {
                    id: base + id,
                    path,
                    size,
                    resumed_from,
                },
                Event::Chunk { id, bytes } => Event::Chunk {
                    id: base + id,
                    bytes,
                },
                Event::Fetched { id, outcome } => Event::Fetched {
                    id: base + id,
                    outcome,
                },
                Event::Uploaded { id, outcome } => Event::Uploaded {
                    id: base + id,
                    outcome,
                },
                Event::Failed { id, path, reason } => Event::Failed {
                    id: id.map(|i| base + i),
                    path,
                    reason,
                },
                Event::Cancelled { id } => Event::Cancelled {
                    id: id.map(|i| base + i),
                },
                other => other,
            };
            let _ = tx.send(UiEvent { op: id, event });
        });
        (id, reporter)
    }

    /// Close a run: its rows retire into one history line that names every loss.
    pub fn finish_op(&self, op: u64, mut summary: RunSummary) {
        self.cancel_tokens
            .lock()
            .expect("cancel tokens")
            .remove(&op);
        let mut transfers = self.transfers;
        let mut st = transfers.write();
        if let Some(pos) = st.ops.iter().position(|o| o.id == op) {
            let run = st.ops.remove(pos);
            st.completed_transferred += run.transferred();
            summary.failures.extend(run.failures);
            if summary.files == 0 {
                summary.files = run.rows.len();
            }
            if !matches!(run.kind, OpKind::Push) {
                if summary.thumb_paths.is_empty() {
                    let mut sampled: Vec<String> = run
                        .preview_paths
                        .iter()
                        .take(MAX_HISTORY_THUMBS)
                        .cloned()
                        .collect();
                    if sampled.len() < MAX_HISTORY_THUMBS {
                        for path in run
                            .rows
                            .iter()
                            .filter(|r| matches!(r.status, RowStatus::Done))
                            .map(|r| &r.path)
                            .filter(|p| crate::thumbs::is_local_image(p))
                        {
                            if !sampled.iter().any(|s| s == path) {
                                sampled.push(path.clone());
                                if sampled.len() >= MAX_HISTORY_THUMBS {
                                    break;
                                }
                            }
                        }
                    }
                    summary.thumb_paths = sampled;
                }
                if summary.done_files.is_empty() {
                    let done: Vec<(String, u64)> = run
                        .rows
                        .iter()
                        .filter(|r| matches!(r.status, RowStatus::Done))
                        .map(|r| (r.path.clone(), r.received))
                        .collect();
                    let skip = done.len().saturating_sub(MAX_HISTORY_FILES);
                    summary.done_files = done.into_iter().skip(skip).collect();
                }
            }
        }
        if st.ops.is_empty() {
            st.completed_transferred = 0;
            st.batch_started_at = None;
            st.global_samples.clear();
            st.global_speed = 0.0;
            st.global_avg_speed = 0.0;
            st.global_eta_secs = None;
            st.global_speed_history.clear();
            st.last_global_rate_at = None;
        } else {
            st.last_global_rate_at = None;
        }
        st.history.insert(0, summary);
    }
}

/// UI refresh cadence for live transfer progress (~20 Hz). Fast enough that byte counters feel
/// live and CSS width transitions glide continuously on 60–240 Hz displays, without re-rendering
/// on every incoming TCP chunk.
const FLUSH_INTERVAL: Duration = Duration::from_millis(50);

/// How often rolling speeds and ETAs are recomputed (2 Hz), keeping rate and countdown labels
/// calm while progress bars and byte counts continue updating at [`FLUSH_INTERVAL`].
const RATE_UPDATE_INTERVAL: Duration = Duration::from_millis(500);

/// How often a new `(time, bytes)` point is appended to the rolling speed window, keeping the
/// sample deque tiny (20 entries for a 10 s window) regardless of UI refresh rate.
const SPEED_SAMPLE_STEP: Duration = RATE_UPDATE_INTERVAL;

/// Rolling window for download/upload speed averaging.
const SPEED_WINDOW: Duration = Duration::from_secs(10);

/// Grace period a finished slot lingers in `Cooling` before retiring if no new file claims it.
const SLOT_RETIRE_AFTER: Duration = Duration::from_millis(2_500);

/// Number of 2 Hz speed points kept for the global throughput sparkline (20 s history).
const GLOBAL_SPEED_HISTORY_LEN: usize = 40;

fn sample_speed(
    samples: &mut std::collections::VecDeque<(Instant, u64)>,
    now: Instant,
    bytes: u64,
) -> f64 {
    let should_push = samples
        .back()
        .is_none_or(|(t, _)| now.duration_since(*t) >= SPEED_SAMPLE_STEP);
    if should_push {
        samples.push_back((now, bytes));
    }
    while samples.len() > 2 && now.duration_since(samples[0].0) > SPEED_WINDOW {
        samples.pop_front();
    }
    match samples.front() {
        Some((t0, b0)) if now > *t0 => {
            (bytes.saturating_sub(*b0)) as f64 / now.duration_since(*t0).as_secs_f64()
        }
        _ => 0.0,
    }
}

fn is_expired_cooling(slot: &SlotEntry, now: Instant) -> bool {
    matches!(
        slot,
        SlotEntry::Cooling { since, .. } if now.duration_since(*since) >= SLOT_RETIRE_AFTER
    )
}

/// Retire expired `Cooling` slots without cascading neighboring active tiles across grid rows and
/// columns: pop trailing expired entries first, then pull only the tail entry into any interior
/// expired cell.
fn retire_expired_slots(slots: &mut Vec<SlotEntry>, now: Instant) -> bool {
    let before = slots.len();
    while slots.last().is_some_and(|s| is_expired_cooling(s, now)) {
        slots.pop();
    }
    let mut i = 0;
    while i < slots.len() {
        if is_expired_cooling(&slots[i], now) {
            slots.swap_remove(i);
            while slots.last().is_some_and(|s| is_expired_cooling(s, now)) {
                slots.pop();
            }
        } else {
            i += 1;
        }
    }
    slots.len() != before
}

fn remove_active_slot(slots: &mut Vec<SlotEntry>, row_id: u64) {
    if let Some(pos) = slots
        .iter()
        .position(|s| matches!(s, SlotEntry::Active { row_id: id } if *id == row_id))
    {
        slots.swap_remove(pos);
    }
}

/// Recompute row and aggregate speed/ETA values when [`RATE_UPDATE_INTERVAL`] (500 ms, 2 Hz) has
/// elapsed since each item's last update, and retire expired `Cooling` slots cleanly.
fn update_rates(st: &mut TransferState, now: Instant) -> bool {
    let mut updated = false;
    for op in &mut st.ops {
        if retire_expired_slots(&mut op.slots, now) {
            updated = true;
        }
        let mut op_active = false;
        for row in &mut op.rows {
            if matches!(row.status, RowStatus::Active) {
                op_active = true;
                if row
                    .last_rate_at
                    .is_none_or(|t| now.duration_since(t) >= RATE_UPDATE_INTERVAL)
                {
                    row.speed = sample_speed(&mut row.samples, now, row.received);
                    row.eta_secs = match (row.size, row.speed > 0.0) {
                        (Some(s), true) => Some(s.saturating_sub(row.received) as f64 / row.speed),
                        _ => None,
                    };
                    row.last_rate_at = Some(now);
                    updated = true;
                }
            }
        }
        if (op_active || !op.rows.is_empty())
            && op
                .last_rate_at
                .is_none_or(|t| now.duration_since(t) >= RATE_UPDATE_INTERVAL)
        {
            let transferred = op.transferred();
            op.speed = sample_speed(&mut op.samples, now, transferred);
            op.avg_speed = if now > op.started_at {
                transferred as f64 / now.duration_since(op.started_at).as_secs_f64()
            } else {
                0.0
            };
            let known_total = !op.folder || op.walk_done || op.planned.is_some();
            op.eta_secs = match (op.total_bytes(), op.speed > 0.0, known_total) {
                (Some(t), true, true) => Some(t.saturating_sub(op.received()) as f64 / op.speed),
                _ => None,
            };
            op.last_rate_at = Some(now);
            updated = true;
        }
    }
    if !st.ops.is_empty()
        && st
            .last_global_rate_at
            .is_none_or(|t| now.duration_since(t) >= RATE_UPDATE_INTERVAL)
    {
        let transferred = st.global_transferred();
        st.global_speed = sample_speed(&mut st.global_samples, now, transferred);
        st.global_avg_speed = st
            .batch_started_at
            .filter(|t0| now > *t0)
            .map(|t0| transferred as f64 / now.duration_since(t0).as_secs_f64())
            .unwrap_or(0.0);
        st.global_eta_secs = match (st.global_total_bytes(), st.global_speed > 0.0) {
            (Some(total), true) => {
                Some(total.saturating_sub(st.global_received()) as f64 / st.global_speed)
            }
            _ => None,
        };
        st.global_speed_history.push_back(st.global_speed);
        while st.global_speed_history.len() > GLOBAL_SPEED_HISTORY_LEN {
            st.global_speed_history.pop_front();
        }
        st.last_global_rate_at = Some(now);
        updated = true;
    }
    updated
}

/// The hand-off's own loop: every later activation's arguments, read the way this process's argv
/// was read, and opened in the window that already exists. `spawn_forever` rather than a scope's
/// task because the queue has to outlive whatever was rendering when the link arrived — a hand-off
/// during a modal close, or after the Share view was swapped away, still has to land.
pub fn spawn_handoff(app: App, mut incoming: crate::instance::Incoming) {
    let mut app = app;
    spawn_forever(async move {
        while let Some(args) = incoming.recv().await {
            if let Some(p) = crate::wire_dump_path().or_else(|| {
                app.prefs
                    .peek()
                    .wire_dump
                    .then(crate::prefs::default_wire_dump_path)
                    .flatten()
            }) {
                crate::prefs::append_ui_args_dump(&p, "handoff", &args);
            }
            match crate::link::from_args(&args) {
                Some(crate::link::Argument::Share(link)) => {
                    // The only trace a hand-off leaves that a log can show — the window switching
                    // views is invisible to anything but the screen. The link itself is not
                    // written: `RUST_LOG` output is what gets pasted into issues, and a share link
                    // can carry its password.
                    tracing::debug!("hand-off opened a share link");
                    app.open_link(link);
                }
                Some(crate::link::Argument::Invoker { browser_id, seq }) => {
                    tracing::debug!("hand-off started an invoker transfer");
                    app.open_invoker(browser_id, seq);
                }
                Some(crate::link::Argument::Unrecognized(token)) => app.reject_link(token),
                // An activation with no link at all: the window is already open, which is exactly
                // what this second process was prevented from adding. Silence is the answer.
                None => {}
            }
        }
    });
}

/// One loop for the whole app: batch incoming progress events every 50 ms (~20 Hz) for smooth
/// progress bars and byte counters while refreshing 10 s rolling speeds and ETAs at 500 ms
/// (2 Hz). When no ops are running, blocks on `rx.recv()` with zero CPU wakeups.
pub fn spawn_drain(app: App, mut rx: UnboundedReceiver<UiEvent>) {
    let mut app = app;
    spawn(async move {
        loop {
            let has_ops = !app.transfers.peek().ops.is_empty();
            let mut batch: Vec<UiEvent> = Vec::new();
            if has_ops {
                let deadline = tokio::time::Instant::now() + FLUSH_INTERVAL;
                loop {
                    let remain = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remain.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(remain, rx.recv()).await {
                        Ok(Some(ev)) => {
                            batch.push(ev);
                            while let Ok(ev) = rx.try_recv() {
                                batch.push(ev);
                            }
                        }
                        Ok(None) => return,
                        Err(_) => break,
                    }
                }
            } else {
                match rx.recv().await {
                    Some(ev) => {
                        batch.push(ev);
                        while let Ok(ev) = rx.try_recv() {
                            batch.push(ev);
                        }
                    }
                    None => break,
                }
            }

            let mut st = app.transfers.peek().clone();
            let changed = !batch.is_empty();
            for ev in batch {
                apply(&mut st, ev);
            }
            let now = Instant::now();
            let rates_changed = update_rates(&mut st, now);
            if changed || rates_changed {
                app.transfers.set(st);
            }
        }
    });
}

fn apply(st: &mut TransferState, ev: UiEvent) {
    let Some(op) = st.ops.iter_mut().find(|o| o.id == ev.op) else {
        return;
    };
    let now = Instant::now();
    let mut reset_global = false;
    match ev.event {
        Event::Kind { folder, .. } => op.folder = folder,
        Event::Destination { dir } => op.destination = Some(dir.display().to_string()),
        Event::Planned { files, bytes } => {
            op.planned = Some((files, bytes));
            op.last_rate_at = None;
            reset_global = true;
        }
        Event::Done => {
            op.walk_done = true;
            op.last_rate_at = None;
            reset_global = true;
        }
        Event::Note { message } => {
            if op.notes.last() != Some(&message) {
                op.notes.push(message);
            }
        }
        // Kept with the notes rather than on its own: the window has no bar to print above, and a
        // throughput verdict is a line the run said about itself.
        Event::Notice { notice } => {
            if op.notes.last().map(String::as_str) != Some(notice.text.as_str()) {
                op.notes.push(notice.text);
            }
        }
        Event::Started {
            id,
            path,
            size,
            resumed_from,
        } => {
            // Recycle the lowest Cooling cell in place so neighboring active slots stay steady and
            // trailing vacant slots never accumulate when the pool rebalances.
            if let Some(cell) = op
                .slots
                .iter_mut()
                .find(|s| matches!(s, SlotEntry::Cooling { .. }))
            {
                *cell = SlotEntry::Active { row_id: id };
            } else {
                op.slots.push(SlotEntry::Active { row_id: id });
            }
            let mut samples = std::collections::VecDeque::new();
            samples.push_back((now, resumed_from));
            op.rows.push(TransferRow {
                id,
                path,
                size,
                received: resumed_from,
                resumed_from,
                status: RowStatus::Active,
                speed: 0.0,
                eta_secs: None,
                last_rate_at: None,
                samples,
                note: None,
            });
        }
        Event::Chunk { id, bytes } => {
            if let Some(row) = op.rows.iter_mut().find(|r| r.id == id) {
                row.received += bytes;
            }
        }
        Event::Fetched { id, outcome } => {
            let note = match outcome.disposition {
                Disposition::AlreadyComplete => {
                    Some("already complete — sealed without refetching".to_string())
                }
                Disposition::Downloaded if outcome.resumed_from > 0 => {
                    Some(format!("resumed from {}", fmt::bytes(outcome.resumed_from)))
                }
                Disposition::Downloaded => None,
            };
            let target_path = outcome.target.display().to_string();
            if let Some(row) = op.rows.iter_mut().find(|r| r.id == id) {
                row.path = target_path.clone();
                row.status = RowStatus::Done;
                row.received = outcome.bytes;
                row.note = note;
                if let Some(cell) = op
                    .slots
                    .iter_mut()
                    .find(|s| matches!(s, SlotEntry::Active { row_id } if *row_id == id))
                {
                    *cell = SlotEntry::Cooling {
                        since: now,
                        path: target_path.clone(),
                        bytes: outcome.bytes,
                    };
                }
            } else {
                // Already-complete files skip `Event::Started`; record a closed row so
                // `done/total` and received bytes stay accurate while scanning resumed folders.
                op.rows.push(TransferRow {
                    id,
                    path: target_path.clone(),
                    size: Some(outcome.bytes),
                    received: outcome.bytes,
                    resumed_from: outcome.bytes,
                    status: RowStatus::Done,
                    speed: 0.0,
                    eta_secs: None,
                    last_rate_at: None,
                    samples: std::collections::VecDeque::new(),
                    note,
                });
            }
            op.record_preview(&target_path);
        }
        Event::Uploaded { id, outcome } => {
            if let Some(row) = op.rows.iter_mut().find(|r| r.id == id) {
                row.status = RowStatus::Done;
                row.received = outcome.bytes;
                row.note = if outcome.renamed {
                    Some(format!(
                        "name taken — the drive filed it as {}",
                        outcome.target
                    ))
                } else if outcome.resumed_blocks > 0 {
                    Some(format!(
                        "resumed — {} block(s) the drive already held were not sent again",
                        outcome.resumed_blocks
                    ))
                } else {
                    None
                };
                if let Some(cell) = op
                    .slots
                    .iter_mut()
                    .find(|s| matches!(s, SlotEntry::Active { row_id } if *row_id == id))
                {
                    *cell = SlotEntry::Cooling {
                        since: now,
                        path: row.path.clone(),
                        bytes: outcome.bytes,
                    };
                }
            }
        }
        Event::Failed { id, path, reason } => match id {
            Some(id) => {
                remove_active_slot(&mut op.slots, id);
                if let Some(row) = op.rows.iter_mut().find(|r| r.id == id) {
                    row.status = RowStatus::Failed(reason);
                } else {
                    op.failures.push((path, reason));
                }
            }
            None => op.failures.push((path, reason)),
        },
        Event::Skipped { path, bytes } => {
            // A file the drive already holds: settled, not failed. It opened no upload and has no
            // id to key a row by, so it gets a closed row of its own with the sentinel id no
            // chunk will ever match.
            op.rows.push(TransferRow {
                id: u64::MAX,
                path,
                size: Some(bytes),
                received: bytes,
                resumed_from: bytes,
                status: RowStatus::Done,
                speed: 0.0,
                eta_secs: None,
                last_rate_at: None,
                samples: std::collections::VecDeque::new(),
                note: Some("already in the drive — not sent again".to_string()),
            });
        }
        // A cancelled row keeps the bytes it received and says so; the run itself closes through
        // its `Err(Cancelled)` result (`finish_op` retires it into history). A `None` id opened no
        // row — the stop is the run's own news, not a row's.
        Event::Cancelled { id } => {
            if let Some(id) = id {
                remove_active_slot(&mut op.slots, id);
                if let Some(row) = op.rows.iter_mut().find(|r| r.id == id) {
                    row.status = RowStatus::Cancelled;
                    row.note = Some("cancelled — bytes kept for resume".to_string());
                }
            }
        }
    }
    if reset_global {
        st.last_global_rate_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_prefix_handles_exact_and_nested_without_clobbering_siblings() {
        assert_eq!(
            App::rewrite_prefix("/Old", "/Old", "/New"),
            Some("/New".to_string())
        );
        assert_eq!(
            App::rewrite_prefix("/Old/sub/file.jpg", "/Old", "/New"),
            Some("/New/sub/file.jpg".to_string())
        );
        assert_eq!(App::rewrite_prefix("/OldTwo", "/Old", "/New"), None);
        assert_eq!(App::rewrite_prefix("/Parent/Old", "/Old", "/New"), None);

        let chain = vec![
            ("/A".to_string(), "/B".to_string()),
            ("/B".to_string(), "/C".to_string()),
        ];
        assert_eq!(App::apply_renames(&chain, "/A/sub"), "/C/sub");
        assert_eq!(App::apply_renames(&chain, "/Alpha"), "/Alpha");
    }

    #[test]
    fn update_rates_holds_speed_and_eta_steady_between_2hz_ticks() {
        let t0 = Instant::now();
        let mut samples = std::collections::VecDeque::new();
        samples.push_back((t0, 0));
        let mut op_samples = std::collections::VecDeque::new();
        op_samples.push_back((t0, 0));
        let mut global_samples = std::collections::VecDeque::new();
        global_samples.push_back((t0, 0));

        let mut st = TransferState {
            ops: vec![OpRun {
                id: 1,
                label: "get /dir".to_string(),
                kind: OpKind::Pull,
                concurrency: 24,
                started_at: t0,
                rows: vec![TransferRow {
                    id: 10,
                    path: "/dir/a.bin".to_string(),
                    size: Some(1_000),
                    received: 100,
                    resumed_from: 0,
                    status: RowStatus::Active,
                    speed: 0.0,
                    eta_secs: None,
                    last_rate_at: None,
                    samples,
                    note: None,
                }],
                slots: vec![SlotEntry::Active { row_id: 10 }],
                speed: 0.0,
                avg_speed: 0.0,
                eta_secs: None,
                last_rate_at: None,
                samples: op_samples,
                failures: Vec::new(),
                planned: Some((1, 1_000)),
                walk_done: false,
                destination: None,
                folder: true,
                notes: Vec::new(),
                preview_paths: std::collections::VecDeque::new(),
                done_image_count: 0,
            }],
            history: Vec::new(),
            completed_transferred: 0,
            batch_started_at: Some(t0),
            global_samples,
            global_speed: 0.0,
            global_avg_speed: 0.0,
            global_eta_secs: None,
            global_speed_history: std::collections::VecDeque::new(),
            last_global_rate_at: None,
        };

        // First flush after 100 ms calculates initial rate and ETA.
        let t1 = t0 + Duration::from_millis(100);
        assert!(update_rates(&mut st, t1));
        assert!((st.ops[0].rows[0].speed - 1000.0).abs() < 1.0);
        assert!((st.ops[0].rows[0].eta_secs.unwrap() - 0.9).abs() < 0.01);
        assert!((st.ops[0].speed - 1000.0).abs() < 1.0);
        assert!((st.ops[0].avg_speed - 1000.0).abs() < 1.0);
        assert!((st.ops[0].eta_secs.unwrap() - 0.9).abs() < 0.01);
        assert!((st.global_speed - 1000.0).abs() < 1.0);
        assert!((st.global_avg_speed - 1000.0).abs() < 1.0);
        assert!((st.global_eta_secs.unwrap() - 0.9).abs() < 0.01);

        // Even as bytes advance inside the 500 ms window, rate and ETA remain calm.
        st.ops[0].rows[0].received = 500;
        let t2 = t1 + Duration::from_millis(200);
        assert!(!update_rates(&mut st, t2));
        assert!((st.ops[0].rows[0].speed - 1000.0).abs() < 1.0);
        assert!((st.ops[0].rows[0].eta_secs.unwrap() - 0.9).abs() < 0.01);
        assert!((st.ops[0].speed - 1000.0).abs() < 1.0);
        assert!((st.ops[0].eta_secs.unwrap() - 0.9).abs() < 0.01);
        assert!((st.global_speed - 1000.0).abs() < 1.0);

        // At >= 500 ms, speed and ETA recompute from updated bytes.
        let t3 = t1 + RATE_UPDATE_INTERVAL;
        assert!(update_rates(&mut st, t3));
        // 500 bytes across 0.6s => ~833.33 B/s, remaining 500 bytes => 0.6s
        assert!((st.ops[0].rows[0].speed - (500.0 / 0.6)).abs() < 2.0);
        assert!((st.ops[0].rows[0].eta_secs.unwrap() - 0.6).abs() < 0.02);
        assert!((st.ops[0].speed - (500.0 / 0.6)).abs() < 2.0);
        assert!((st.ops[0].avg_speed - (500.0 / 0.6)).abs() < 2.0);
        assert!((st.ops[0].eta_secs.unwrap() - 0.6).abs() < 0.02);
        assert!((st.global_speed - (500.0 / 0.6)).abs() < 2.0);
        assert!((st.global_avg_speed - (500.0 / 0.6)).abs() < 2.0);
        assert!((st.global_eta_secs.unwrap() - 0.6).abs() < 0.02);
    }

    #[test]
    fn global_stats_track_avg_speed_eta_and_slot_budget_at_2hz() {
        let t0 = Instant::now();
        let make_row = |id: u64, size: u64, received: u64| TransferRow {
            id,
            path: format!("/f{id}"),
            size: Some(size),
            received,
            resumed_from: 0,
            status: RowStatus::Active,
            speed: 0.0,
            eta_secs: None,
            last_rate_at: None,
            samples: std::collections::VecDeque::from([(t0, 0)]),
            note: None,
        };

        let mut st = TransferState {
            ops: vec![
                OpRun {
                    id: 1,
                    label: "get /a".to_string(),
                    kind: OpKind::Pull,
                    concurrency: 24,
                    started_at: t0,
                    rows: vec![make_row(1, 2_000, 1_000), make_row(2, 2_000, 1_000)],
                    slots: vec![
                        SlotEntry::Active { row_id: 1 },
                        SlotEntry::Active { row_id: 2 },
                    ],
                    speed: 0.0,
                    avg_speed: 0.0,
                    eta_secs: None,
                    last_rate_at: None,
                    samples: std::collections::VecDeque::from([(t0, 0)]),
                    failures: Vec::new(),
                    planned: Some((2, 4_000)),
                    walk_done: false,
                    destination: None,
                    folder: true,
                    notes: Vec::new(),
                    preview_paths: std::collections::VecDeque::new(),
                    done_image_count: 0,
                },
                OpRun {
                    id: 2,
                    label: "get /b".to_string(),
                    kind: OpKind::Pull,
                    concurrency: 16,
                    started_at: t0,
                    rows: vec![make_row(3, 4_000, 2_000)],
                    slots: vec![SlotEntry::Active { row_id: 3 }],
                    speed: 0.0,
                    avg_speed: 0.0,
                    eta_secs: None,
                    last_rate_at: None,
                    samples: std::collections::VecDeque::from([(t0, 0)]),
                    failures: Vec::new(),
                    planned: Some((1, 4_000)),
                    walk_done: false,
                    destination: None,
                    folder: true,
                    notes: Vec::new(),
                    preview_paths: std::collections::VecDeque::new(),
                    done_image_count: 0,
                },
            ],
            history: Vec::new(),
            completed_transferred: 0,
            batch_started_at: Some(t0),
            global_samples: std::collections::VecDeque::from([(t0, 0)]),
            global_speed: 0.0,
            global_avg_speed: 0.0,
            global_eta_secs: None,
            global_speed_history: std::collections::VecDeque::new(),
            last_global_rate_at: None,
        };

        assert_eq!(st.active_slots(), 3);
        assert_eq!(st.slot_budget(), 24);
        assert_eq!(st.global_file_totals(), Some((0, 3)));
        assert_eq!(st.global_total_bytes(), Some(8_000));
        assert_eq!(st.global_received(), 4_000);

        let t1 = t0 + Duration::from_secs(2);
        assert!(update_rates(&mut st, t1));
        assert!((st.global_speed - 2_000.0).abs() < 1.0);
        assert!((st.global_avg_speed - 2_000.0).abs() < 1.0);
        assert!((st.global_eta_secs.unwrap() - 2.0).abs() < 0.01);
        assert_eq!(st.global_speed_history.len(), 1);

        // First op retires into completed_transferred; total transferred stays monotonic (4000 bytes).
        let finished = st.ops.remove(0);
        st.completed_transferred += finished.transferred();
        st.last_global_rate_at = None;
        let t2 = t1 + RATE_UPDATE_INTERVAL;
        st.ops[0].rows[0].received = 3_000;
        assert!(update_rates(&mut st, t2));
        // 5000 total bytes over 2.5 s batch => avg_speed == 2000 B/s.
        assert_eq!(st.global_transferred(), 5_000);
        assert!((st.global_avg_speed - 2_000.0).abs() < 1.0);
        assert_eq!(st.slot_budget(), 16);
        assert_eq!(st.global_speed_history.len(), 2);
    }

    #[test]
    fn slots_recycle_cooling_in_place_and_retire_after_grace_period() {
        let t0 = Instant::now();
        let mut st = TransferState {
            ops: vec![OpRun {
                id: 1,
                label: "get /dir".to_string(),
                kind: OpKind::Pull,
                concurrency: 24,
                started_at: t0,
                rows: Vec::new(),
                slots: Vec::new(),
                speed: 0.0,
                avg_speed: 0.0,
                eta_secs: None,
                last_rate_at: None,
                samples: std::collections::VecDeque::from([(t0, 0)]),
                failures: Vec::new(),
                planned: None,
                walk_done: false,
                destination: None,
                folder: true,
                notes: Vec::new(),
                preview_paths: std::collections::VecDeque::new(),
                done_image_count: 0,
            }],
            history: Vec::new(),
            completed_transferred: 0,
            batch_started_at: Some(t0),
            global_samples: std::collections::VecDeque::from([(t0, 0)]),
            global_speed: 0.0,
            global_avg_speed: 0.0,
            global_eta_secs: None,
            global_speed_history: std::collections::VecDeque::new(),
            last_global_rate_at: None,
        };

        for (id, name) in [(1, "/dir/a.jpg"), (2, "/dir/b.jpg")] {
            apply(
                &mut st,
                UiEvent {
                    op: 1,
                    event: Event::Started {
                        id,
                        path: name.to_string(),
                        size: Some(100),
                        resumed_from: 0,
                    },
                },
            );
        }
        assert_eq!(st.ops[0].slots.len(), 2);

        // Completing file 1 turns index 0 into Cooling while file 2 keeps index 1.
        apply(
            &mut st,
            UiEvent {
                op: 1,
                event: Event::Fetched {
                    id: 1,
                    outcome: terabox_core::transfer::Outcome {
                        target: std::path::PathBuf::from("/tmp/a.jpg"),
                        bytes: 100,
                        disposition: Disposition::Downloaded,
                        resumed_from: 0,
                        md5: None,
                        md5_expected: None,
                        md5_matched: None,
                        md5_provenance: None,
                    },
                },
            },
        );
        assert!(matches!(st.ops[0].slots[0], SlotEntry::Cooling { .. }));
        assert!(matches!(
            st.ops[0].slots[1],
            SlotEntry::Active { row_id: 2 }
        ));

        // File 3 claims cooling index 0 in place; file 2 still never jumped.
        apply(
            &mut st,
            UiEvent {
                op: 1,
                event: Event::Started {
                    id: 3,
                    path: "/dir/c.jpg".to_string(),
                    size: Some(100),
                    resumed_from: 0,
                },
            },
        );
        assert_eq!(st.ops[0].slots.len(), 2);
        assert!(matches!(
            st.ops[0].slots[0],
            SlotEntry::Active { row_id: 3 }
        ));
        assert!(matches!(
            st.ops[0].slots[1],
            SlotEntry::Active { row_id: 2 }
        ));

        // Completing file 3 puts index 0 back to Cooling; once grace elapses, it retires cleanly.
        apply(
            &mut st,
            UiEvent {
                op: 1,
                event: Event::Fetched {
                    id: 3,
                    outcome: terabox_core::transfer::Outcome {
                        target: std::path::PathBuf::from("/tmp/c.jpg"),
                        bytes: 100,
                        disposition: Disposition::Downloaded,
                        resumed_from: 0,
                        md5: None,
                        md5_expected: None,
                        md5_matched: None,
                        md5_provenance: None,
                    },
                },
            },
        );
        let cooling_since = match st.ops[0].slots[0] {
            SlotEntry::Cooling { since, .. } => since,
            SlotEntry::Active { .. } => panic!("expected Cooling slot at index 0"),
        };
        // Prime initial 2 Hz rate timestamps first, then verify a tick inside the grace period
        // neither recomputes rates nor retires the cooling cell.
        assert!(update_rates(&mut st, cooling_since));
        assert!(!update_rates(
            &mut st,
            cooling_since + Duration::from_millis(200)
        ));
        assert_eq!(st.ops[0].slots.len(), 2);

        assert!(update_rates(
            &mut st,
            cooling_since + SLOT_RETIRE_AFTER + Duration::from_millis(50)
        ));
        assert_eq!(st.ops[0].slots.len(), 1);
        assert!(matches!(
            st.ops[0].slots[0],
            SlotEntry::Active { row_id: 2 }
        ));

        // Caps speed history at GLOBAL_SPEED_HISTORY_LEN across ticks.
        let mut tick = cooling_since + SLOT_RETIRE_AFTER + RATE_UPDATE_INTERVAL;
        for _ in 0..(GLOBAL_SPEED_HISTORY_LEN + 10) {
            tick += RATE_UPDATE_INTERVAL;
            update_rates(&mut st, tick);
        }
        assert_eq!(st.global_speed_history.len(), GLOBAL_SPEED_HISTORY_LEN);
    }

    #[test]
    fn retire_expired_slots_compacts_from_tail_without_shifting_neighbors() {
        let now = Instant::now();
        let expired = now - SLOT_RETIRE_AFTER - Duration::from_millis(50);

        // Trailing expired cooling slot pops cleanly without touching active slots.
        let mut slots = vec![
            SlotEntry::Active { row_id: 1 },
            SlotEntry::Active { row_id: 2 },
            SlotEntry::Cooling {
                since: expired,
                path: "/dir/tail.jpg".to_string(),
                bytes: 100,
            },
        ];
        assert!(retire_expired_slots(&mut slots, now));
        assert_eq!(slots.len(), 2);
        assert!(matches!(slots[0], SlotEntry::Active { row_id: 1 }));
        assert!(matches!(slots[1], SlotEntry::Active { row_id: 2 }));

        // Interior expired cooling slot pulls only the tail entry into index 0 while leaving
        // middle active slots (row 2 and row 3) pinned at indices 1 and 2.
        let mut slots = vec![
            SlotEntry::Cooling {
                since: expired,
                path: "/dir/head.jpg".to_string(),
                bytes: 100,
            },
            SlotEntry::Active { row_id: 2 },
            SlotEntry::Active { row_id: 3 },
            SlotEntry::Active { row_id: 4 },
        ];
        assert!(retire_expired_slots(&mut slots, now));
        assert_eq!(slots.len(), 3);
        assert!(matches!(slots[0], SlotEntry::Active { row_id: 4 }));
        assert!(matches!(slots[1], SlotEntry::Active { row_id: 2 }));
        assert!(matches!(slots[2], SlotEntry::Active { row_id: 3 }));
    }

    #[test]
    fn record_preview_samples_every_fifth_image_with_fifo_eviction() {
        let t0 = Instant::now();
        let mut run = OpRun {
            id: 1,
            label: "get /photos".to_string(),
            kind: OpKind::Pull,
            concurrency: 24,
            started_at: t0,
            rows: Vec::new(),
            slots: Vec::new(),
            speed: 0.0,
            avg_speed: 0.0,
            eta_secs: None,
            last_rate_at: None,
            samples: std::collections::VecDeque::from([(t0, 0)]),
            failures: Vec::new(),
            planned: None,
            walk_done: false,
            destination: None,
            folder: true,
            notes: Vec::new(),
            preview_paths: std::collections::VecDeque::new(),
            done_image_count: 0,
        };

        // Non-images never enter the preview ring or shift the image stride counter.
        run.record_preview("/photos/clip.mp4");
        run.record_preview("/photos/notes.txt");
        assert_eq!(run.done_image_count, 0);
        assert!(run.preview_paths.is_empty());

        for i in 0..5usize {
            run.record_preview(&format!("/photos/img_{i:03}.jpg"));
        }
        assert_eq!(run.done_image_count, 5);
        assert_eq!(run.preview_paths.len(), 1);
        assert_eq!(run.preview_paths[0], "/photos/img_000.jpg");

        run.record_preview("/photos/img_005.jpg");
        assert_eq!(run.done_image_count, 6);
        assert_eq!(run.preview_paths.len(), 2);
        assert_eq!(run.preview_paths[1], "/photos/img_005.jpg");

        // Reaching 100 images yields samples 0, 5, ..., 95 (20 samples), keeping only the newest
        // MAX_ACTIVE_PREVIEWS (16): 20, 25, ..., 95 in FIFO order.
        for i in 6..100usize {
            run.record_preview(&format!("/photos/img_{i:03}.jpg"));
        }
        assert_eq!(run.done_image_count, 100);
        assert_eq!(run.preview_paths.len(), MAX_ACTIVE_PREVIEWS);
        assert_eq!(
            run.preview_paths.front().map(String::as_str),
            Some("/photos/img_020.jpg")
        );
        assert_eq!(
            run.preview_paths.back().map(String::as_str),
            Some("/photos/img_095.jpg")
        );
    }
}

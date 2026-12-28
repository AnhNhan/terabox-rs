//! The drive browser: breadcrumbs, a listing of the current folder, and the things a
//! person does with entries — pull them down, push files up, share, rename, move, delete,
//! and make new folders. One scoped input asks the questions: "This folder" narrows the
//! painted listing instantly, "Whole drive" searches the server (optionally folders only);
//! results reuse the listing's rows and actions until the user navigates or goes back. A local filter
//! narrows the painted folder and the column headers sort it — session-only display state
//! over entries already fetched, no ops call of its own.

use dioxus_native::prelude::*;
use terabox_core::CancellationToken;
use terabox_core::error::TeraBoxError;
use terabox_core::ops::{Entry, FolderCount, SearchReport};

use crate::fmt;
use crate::opsx;
use crate::state::{App, Modal};
use crate::ui::{
    Btn, BtnKind, Check, CheckBox, Empty, Icon, IconBtn, SkeletonRows, Spinner, TextInput,
};

/// A whole-drive search, separate from the folder listing: results replace the listing
/// until the user navigates or goes back. The key and the folders-only flag are snapshotted
/// so editing the box or the check does not rewrite the answer already on screen — the
/// empty state needs the flag to say "no folders among N" rather than "nothing matched".
///
/// `Ready` carries *two* things the header has to keep apart: the drive's own report, and the
/// rows actually on screen with the words that say where they came from. When the walk answered,
/// `source` is `None` and the rows are the report's. When the cache answered — refused, or inside
/// the no-ask tier — the rows are the store's, `report` is `None`, and `source` is the only thing
/// standing between this picture and a reader assuming the drive said it.
#[derive(Clone)]
enum Search {
    Idle,
    Loading,
    Ready {
        key: String,
        folders_only: bool,
        rows: Vec<Entry>,
        report: Option<SearchReport>,
        source: Option<String>,
    },
    Error(String, Option<String>),
}

/// The folder picture, with the same discipline: the live listing, or the cache's rows and the
/// sentence that names their age. A paint that cannot say which it is showing is the exact
/// confusion the account-scoped keys were fought for.
#[derive(Clone)]
enum Load {
    Waiting,
    /// The drive answered these rows.
    Live(Vec<Entry>),
    /// The store answered them. `refusal` names the ask that was refused when there was one.
    Cached {
        entries: Vec<Entry>,
        label: String,
        refusal: Option<String>,
    },
    Error(String, Option<String>, bool),
}

impl Load {
    /// Whatever rows are on screen, however they arrived.
    fn rows(&self) -> Option<&Vec<Entry>> {
        match self {
            Self::Waiting | Self::Error(..) => None,
            Self::Live(entries) => Some(entries),
            Self::Cached { entries, .. } => Some(entries),
        }
    }
}

/// Which question the one input asks: the local filter (instant, over the painted folder)
/// or the server search (on Enter, over the whole drive). Explicit scope replaces the two
/// identical unlabeled boxes that made the two asks indistinguishable.
#[derive(Clone, Copy, PartialEq)]
enum Scope {
    Folder,
    Drive,
}

/// The column a folder listing is ordered by. The default (name, ascending) is
/// deterministic — independent of the order the server happened to send.
#[derive(Clone, Copy, PartialEq)]
enum SortKey {
    Name,
    Size,
    Modified,
}

impl SortKey {
    fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "modified",
        }
    }

    fn from_pref(s: &str) -> Self {
        match s {
            "size" => Self::Size,
            "modified" => Self::Modified,
            _ => Self::Name,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum ViewMode {
    List,
    Grid,
}

impl ViewMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Grid => "grid",
        }
    }

    fn from_pref(s: &str) -> Self {
        match s {
            "grid" => Self::Grid,
            _ => Self::List,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TypeFilter {
    All,
    Folders,
    Files,
    Media,
}

impl TypeFilter {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Folders => "Folders",
            Self::Files => "Files",
            Self::Media => "Media",
        }
    }

    fn matches(self, entry: &Entry) -> bool {
        match self {
            Self::All => true,
            Self::Folders => entry.is_dir,
            Self::Files => !entry.is_dir,
            Self::Media => !entry.is_dir && is_media_name(&entry.name),
        }
    }
}

fn is_media_name(name: &str) -> bool {
    let Some(ext) = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        ext.as_str(),
        // Images
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "heic" | "heif" | "avif" | "tif" | "tiff"
            // Videos
            | "mp4" | "mkv" | "mov" | "avi" | "webm" | "flv" | "wmv" | "m4v" | "mpg" | "mpeg" | "ts" | "3gp"
            // Audio
            | "mp3" | "flac" | "wav" | "aac" | "m4a" | "ogg" | "opus" | "wma" | "aiff"
    )
}

/// On-demand recursive file/folder/byte count for a folder in DriveView.
#[derive(Clone)]
enum CountState {
    Idle,
    Running {
        path: String,
        cancel: CancellationToken,
    },
    Ready(FolderCount),
}

/// Case-insensitive natural comparison: ASCII digit runs compare numerically (stripping
/// leading zeros so arbitrarily long numbers never overflow), with shorter runs breaking
/// numeric ties; non-digit characters compare case-insensitively.
fn cmp_natural(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a.char_indices().peekable();
    let mut bi = b.char_indices().peekable();

    while let (Some(&(as_, ac)), Some(&(bs, bc))) = (ai.peek(), bi.peek()) {
        if ac.is_ascii_digit() && bc.is_ascii_digit() {
            let mut ae = a.len();
            while let Some(&(idx, c)) = ai.peek() {
                if !c.is_ascii_digit() {
                    ae = idx;
                    break;
                }
                ai.next();
            }
            let mut be = b.len();
            while let Some(&(idx, c)) = bi.peek() {
                if !c.is_ascii_digit() {
                    be = idx;
                    break;
                }
                bi.next();
            }
            let ad = &a[as_..ae];
            let bd = &b[bs..be];
            let at = ad.trim_start_matches('0');
            let bt = bd.trim_start_matches('0');
            let ord = at
                .len()
                .cmp(&bt.len())
                .then_with(|| at.cmp(bt))
                .then_with(|| ad.len().cmp(&bd.len()));
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        } else {
            let ord = ac.to_lowercase().cmp(bc.to_lowercase());
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
            ai.next();
            bi.next();
        }
    }
    ai.peek()
        .is_some()
        .cmp(&bi.peek().is_some())
        .then_with(|| a.cmp(b))
}

fn cmp_name(a: &str, b: &str, natural: bool) -> std::cmp::Ordering {
    if natural {
        cmp_natural(a, b)
    } else {
        a.to_lowercase().cmp(&b.to_lowercase())
    }
}

/// Compute the visible slice `(start, end)` and top/bottom spacer heights `(top_px, bot_px)`
/// for a virtualized list or grid. Keeps DOM size O(viewport) even for multi-thousand-file folders.
fn virtual_window(
    total: usize,
    cols: usize,
    row_h: f64,
    scroll_top: f64,
    viewport_h: f64,
    overscan_rows: usize,
) -> (usize, usize, f64, f64) {
    if total == 0 || cols == 0 || row_h <= 0.0 {
        return (0, 0, 0.0, 0.0);
    }
    let total_rows = total.div_ceil(cols);
    let first_visible = (scroll_top.max(0.0) / row_h).floor() as usize;
    let visible_rows = (viewport_h.max(row_h) / row_h).ceil() as usize + 1;
    let start_row = first_visible.saturating_sub(overscan_rows).min(total_rows);
    let end_row = (first_visible + visible_rows + overscan_rows).min(total_rows);
    let start = (start_row * cols).min(total);
    let end = (end_row * cols).min(total);
    let top_px = start_row as f64 * row_h;
    let bot_px = total_rows.saturating_sub(end_row) as f64 * row_h;
    (start, end, top_px, bot_px)
}

/// The folder listing as painted: sorted, then narrowed by the filter needle. Pure
/// display logic over entries already fetched, so it is unit-testable without the
/// renderer. Folders stay first under every key and direction; within a group the key
/// compares (desc flips it) and ties break by name ascending (using the active name order).
/// An unknown mtime sorts as oldest (`unwrap_or(0)`) — a date the API never reported must
/// not outrank a real one. The needle is a case-insensitive substring of the name; an
/// empty or whitespace-only needle keeps everything.
fn prepare(
    entries: &[Entry],
    key: SortKey,
    desc: bool,
    natural: bool,
    needle: &str,
    type_filter: TypeFilter,
) -> Vec<Entry> {
    let mut out = entries.to_vec();
    out.sort_by(|a, b| {
        // The folder/file split is not part of the sort: direction never flips it.
        let group = b.is_dir.cmp(&a.is_dir);
        if group != std::cmp::Ordering::Equal {
            return group;
        }
        let ord = match key {
            SortKey::Name => cmp_name(&a.name, &b.name, natural),
            SortKey::Size => a.size.cmp(&b.size),
            SortKey::Modified => a.mtime.unwrap_or(0).cmp(&b.mtime.unwrap_or(0)),
        };
        let ord = if desc { ord.reverse() } else { ord };
        ord.then_with(|| cmp_name(&a.name, &b.name, natural))
    });
    if type_filter != TypeFilter::All {
        out.retain(|e| type_filter.matches(e));
    }
    let needle = needle.trim().to_lowercase();
    if !needle.is_empty() {
        out.retain(|e| e.name.to_lowercase().contains(&needle));
    }
    out
}

/// The sentence a derivation is introduced by: how many folders it read, how old the oldest of
/// them is, and — the part that must not be left to the reader's imagination — whether folders
/// inside the asked scope were never listed at all. "The whole drive" is never said, because the
/// store cannot know it.
fn derived_head(derived: &terabox_core::cache::Derived) -> String {
    if derived.complete() {
        format!(
            "from {} cached folders, {} — every folder in this scope is listed here",
            derived.folders,
            fmt::age(derived.age_secs)
        )
    } else {
        format!(
            "from {} cached folders, {} — {} folder(s) in this scope were never listed, so this is not the whole answer",
            derived.folders,
            fmt::age(derived.age_secs),
            derived.holes
        )
    }
}

/// The same sentence for the machine-shaped block, so a served-under-refusal answer and a
/// pre-walk derivation cannot drift apart in wording.
fn derived_head_of(block: &terabox_core::cache::CachedBlock) -> String {
    let holes = block.holes.unwrap_or(0);
    if holes == 0 {
        format!(
            "from {} cached folders, {}",
            block.folders,
            fmt::age(block.age_secs)
        )
    } else {
        format!(
            "from {} cached folders, {} — {} folder(s) in this scope were never listed",
            block.folders,
            fmt::age(block.age_secs),
            holes
        )
    }
}

/// The sentence that says where a painted picture came from. The age is the whole of it: a folder
/// listed four minutes ago and a folder listed three weeks ago are both pictures of the same
/// folder, and the only thing the user can act on is how far behind the drive they might be.
fn cache_label(age_secs: u64) -> String {
    format!("from cache · {}", fmt::age(age_secs))
}

struct DriveLayout {
    painted: Vec<Entry>,
    prepared: Vec<Entry>,
    entries: Vec<Entry>,
    is_grid: bool,
    tile_px: u32,
    tile_h: f64,
    row_h: f64,
    grid_cols: usize,
    v_start: usize,
    v_end: usize,
    v_top_px: f64,
    v_bot_px: f64,
    searching: bool,
}

impl DriveLayout {
    fn visible(&self) -> &[Entry] {
        if self.v_start < self.v_end && self.v_end <= self.prepared.len() {
            &self.prepared[self.v_start..self.v_end]
        } else {
            &[]
        }
    }

    fn prefetch(&self) -> &[Entry] {
        if self.searching {
            &self.entries[..self.entries.len().min(120)]
        } else {
            let pf_end = (self.v_end + self.grid_cols * 4).min(self.prepared.len());
            &self.prepared[self.v_start.min(pf_end)..pf_end]
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_drive_layout(
    ops: Option<&std::sync::Arc<terabox_core::ops::Ops>>,
    dir: &str,
    dir_stale: bool,
    load: Option<&Load>,
    search: &Search,
    sort_key: SortKey,
    sort_desc: bool,
    name_natural: bool,
    filter: &str,
    type_filter: TypeFilter,
    scale: f32,
    viewport: (f64, f64, f64),
    view_mode: ViewMode,
    tile_px: u32,
) -> DriveLayout {
    let cached_rows = || {
        ops.and_then(|o| o.cached_listing(None, dir).ok().flatten())
            .map(|served| served.entries)
            .unwrap_or_default()
    };
    let painted = if dir_stale {
        cached_rows()
    } else {
        match load {
            Some(l) => l.rows().cloned().unwrap_or_default(),
            None => cached_rows(),
        }
    };
    let prepared = prepare(
        &painted,
        sort_key,
        sort_desc,
        name_natural,
        filter,
        type_filter,
    );
    let searching = matches!(search, Search::Ready { .. });
    let entries = match search {
        Search::Ready { rows, .. } => rows.clone(),
        _ => prepared.clone(),
    };
    let root_px = 16.0 * scale as f64;
    let (scroll_top, vp_w, vp_h) = viewport;
    let is_grid = view_mode == ViewMode::Grid;
    let gap_px = 0.75 * root_px;
    let grid_cols = if is_grid {
        let inner_w = (vp_w - 3.0 * root_px).max(tile_px as f64);
        ((inner_w + gap_px) / (tile_px as f64 + gap_px))
            .floor()
            .max(1.0) as usize
    } else {
        1
    };
    let tile_h = ((tile_px * 3) / 4) as f64 + 6.35 * root_px;
    let row_h = if is_grid {
        tile_h + gap_px
    } else {
        3.4375 * root_px
    };
    let (v_start, v_end, v_top_px, v_bot_px) =
        virtual_window(prepared.len(), grid_cols, row_h, scroll_top, vp_h, 6);
    DriveLayout {
        painted,
        prepared,
        entries,
        is_grid,
        tile_px,
        tile_h,
        row_h,
        grid_cols,
        v_start,
        v_end,
        v_top_px,
        v_bot_px,
        searching,
    }
}

#[component]
pub fn DriveView() -> Element {
    let app = use_context::<App>();
    let path = app.drive_path;
    let mut selection = use_signal(Vec::<String>::new);
    let search_key = use_signal(String::new);
    let mut search = use_signal(|| Search::Idle);
    let mut scope = use_signal(|| Scope::Folder);
    let folders_only = use_signal(|| false);
    // The last dir the listing resource actually fetched: selection clears on navigation,
    // never on a refresh — a background or manual re-list must not wipe what the user picked.
    let mut last_listed = use_signal(String::new);
    // Display preferences are initialized from persisted `ui.toml` prefs.
    let prefs_init = app.prefs.peek().clone();
    let mut filter = use_signal(String::new);
    let mut type_filter = use_signal(|| TypeFilter::All);
    let sort_key = use_signal(move || SortKey::from_pref(&prefs_init.drive_sort_key));
    let sort_desc = use_signal(move || prefs_init.drive_sort_desc);
    let name_natural = use_signal(move || prefs_init.drive_natural_sort);
    let mut view_mode = use_signal(move || ViewMode::from_pref(&prefs_init.drive_view_mode));
    let mut tile_size = use_signal(move || prefs_init.drive_tile_size.clamp(96, 320));
    let mut count = use_signal(|| CountState::Idle);
    // Virtualization viewport state `(scroll_top, client_width, client_height)`.
    let mut viewport = use_signal(|| (0.0f64, 1000.0f64, 720.0f64));
    // Track in-flight folder loads separately from `use_resource`: Dioxus keeps the previous
    // folder's `Some(Load::Live(..))` value while a new navigation's future is pending, so
    // without these two signals the table would stay frozen on the old folder with no spinner.
    let mut loading_dir = use_signal(|| None::<String>);
    let mut loaded_dir = use_signal(String::new);
    let mut thumbs_pending = use_signal(|| 0usize);
    let mut prefetch_cancel = use_signal(CancellationToken::new);
    let mut prefetch_scope = use_signal(|| (String::new(), String::new()));
    use_drop(move || {
        prefetch_cancel.peek().cancel();
    });

    let epoch = app.drive_epoch;
    let ops_sig = app.ops;
    let mut force_sig = app.drive_force;
    let app_load = app.clone();
    let load = use_resource(move || {
        let app_load = app_load.clone();
        async move {
            let _epoch = epoch();
            let dir = path();
            // Consumed here, once: a Refresh forces the next ask and no later navigation is forced by
            // a click the user already spent.
            let forced = *force_sig.peek();
            force_sig.set(false);
            if last_listed.peek().clone() != dir {
                selection.write().clear();
                type_filter.set(TypeFilter::All);
                if let CountState::Running { cancel, .. } = &*count.peek() {
                    cancel.cancel();
                }
                count.set(CountState::Idle);
                let (_, w, h) = *viewport.peek();
                viewport.set((0.0, w, h));
                last_listed.set(dir.clone());
            }
            let Some(ops) = ops_sig() else {
                loading_dir.set(None);
                return Load::Waiting;
            };
            let recently_renamed = app_load.is_recently_renamed_target(&dir);
            // What the store holds for this folder *now*, in the account the window is acting as. The
            // tier decision is core's: this face only asks which arm it landed in.
            let served = ops.cached_listing(None, &dir).ok().flatten();
            // The no-ask tier, and the one gesture that overrides it: a forced refresh asks whatever
            // the store holds. Whether the picture is young enough to stand alone is core's decision
            // (`Served::fresh`), not this face's. Never serve a fresh-cached empty listing while a
            // recent rename of this target may still be settling server-side.
            let skip_empty_renamed =
                recently_renamed && served.as_ref().is_some_and(|s| s.entries.is_empty());
            if !(forced || skip_empty_renamed)
                && let Some(served) = &served
                && served.fresh()
            {
                loading_dir.set(None);
                loaded_dir.set(dir.clone());
                return Load::Cached {
                    entries: served.entries.clone(),
                    label: cache_label(served.age_secs),
                    refusal: None,
                };
            }
            loading_dir.set(Some(dir.clone()));
            let list_res = if recently_renamed {
                // Renames execute asynchronously server-side (`async=2`): opening the renamed folder
                // immediately can momentarily see `NoSuchPath` or `[]`. Poll uncached until rows
                // arrive so transient states never poison the 10-minute cache.
                let mut last = Ok(Vec::new());
                for delay_ms in [0u64, 350, 700, 1200, 2000] {
                    if delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                    }
                    match ops.list_uncached(None, &dir, 1000).await {
                        Ok(entries) if !entries.is_empty() => {
                            if entries.len() < 1000 {
                                let _ = ops.record_listing(None, &dir, &entries);
                            }
                            last = Ok(entries);
                            break;
                        }
                        Ok(entries) => {
                            last = Ok(entries);
                        }
                        Err(e @ TeraBoxError::NoSuchPath(_)) => {
                            last = Err(e);
                        }
                        Err(e) => {
                            last = Err(e);
                            break;
                        }
                    }
                }
                last
            } else {
                ops.list(None, &dir, 1000).await
            };
            let result = match list_res {
                // The ask overwrote the store on its way through core, so the picture is warm for
                // whoever looks next; what is on screen is the drive's own answer, unlabelled.
                // Drop any selected paths that vanished (e.g. after delete, rename, or move).
                Ok(entries) => {
                    selection
                        .write()
                        .retain(|p| entries.iter().any(|e| &e.path == p));
                    Load::Live(entries)
                }
                Err(e) => {
                    let auth = matches!(
                        e,
                        TeraBoxError::AuthRequired
                            | TeraBoxError::NoActiveAccount(_)
                            | TeraBoxError::AuthExpired
                    );
                    // A refusal is the case the store exists for. Its rows are shown and say so, and
                    // the refusal is named in core's words — never presented as the drive's answer.
                    if auth {
                        Load::Error(e.to_string(), e.hint().map(str::to_string), true)
                    } else if !recently_renamed
                        && dir != "/"
                        && matches!(e, TeraBoxError::NoSuchPath(_))
                        && {
                            let h = app_load.drive_history.peek();
                            h.0.len() == 1 && h.1 == 0
                        }
                    {
                        let missing = dir.clone();
                        app_load.save_last_drive_path("/");
                        let mut hist = app_load.drive_history;
                        hist.set((vec!["/".to_string()], 0));
                        let mut path_sig = app_load.drive_path;
                        path_sig.set("/".to_string());
                        app_load.toast(
                            crate::state::ToastKind::Info,
                            "Folder not found",
                            Some(format!("{missing} no longer exists — opened / instead.")),
                        );
                        loading_dir.set(None);
                        return Load::Waiting;
                    } else {
                        match (served, &e) {
                            (Some(served), TeraBoxError::RateLimited { .. }) => Load::Cached {
                                label: cache_label(served.age_secs),
                                refusal: Some(e.to_string()),
                                entries: served.entries,
                            },
                            _ => Load::Error(e.to_string(), e.hint().map(str::to_string), false),
                        }
                    }
                }
            };
            loading_dir.set(None);
            loaded_dir.set(dir);
            result
        }
    });

    let is_loading = loading_dir.read().is_some();
    let dir_stale = loaded_dir.read().as_str() != path().as_str();

    let layout = compute_drive_layout(
        ops_sig.peek().as_ref(),
        &path(),
        dir_stale,
        load.read().as_ref(),
        &search.read(),
        sort_key(),
        sort_desc(),
        name_natural(),
        &filter(),
        type_filter(),
        *app.scale.read(),
        viewport(),
        view_mode(),
        tile_size(),
    );
    let source_note: Option<String> = match &*load.read() {
        Some(Load::Cached { label, refusal, .. }) => Some(match refusal {
            Some(refusal) => format!("{label} — {refusal}"),
            None => label.clone(),
        }),
        _ => None,
    };
    let painted = layout.painted.clone();
    let prepared = layout.prepared.clone();
    // The selection bar acts on what is on screen: search results while searching, the
    // prepared folder listing otherwise — a result folder must download as a folder.
    let entries = layout.entries.clone();
    let selected: Vec<String> = selection.read().clone();

    // Prefetch folder collages and media thumbnails in a reactive effect rather than the
    // component render body, cancelling in-flight tasks when navigating away or unmounting.
    let app_pf = app.clone();
    let path_pf = path;
    let ops_pf = ops_sig;
    use_effect(move || {
        let Some(ops) = ops_pf.read().clone() else {
            return;
        };
        let acct_key = app_pf.active_profile();
        let dir = path_pf();
        let scope_key = (acct_key.clone(), dir.clone());
        if *prefetch_scope.peek() != scope_key {
            prefetch_cancel.peek().cancel();
            prefetch_cancel.set(CancellationToken::new());
            prefetch_scope.set(scope_key);
        }
        let cancel = prefetch_cancel.peek().clone();
        let dir_stale_pf = loaded_dir.read().as_str() != dir.as_str();
        let load_guard = load.read();
        let search_guard = search.read();
        let pf_layout = compute_drive_layout(
            Some(&ops),
            &dir,
            dir_stale_pf,
            load_guard.as_ref(),
            &search_guard,
            sort_key(),
            sort_desc(),
            name_natural(),
            &filter(),
            type_filter(),
            *app_pf.scale.read(),
            viewport(),
            view_mode(),
            tile_size(),
        );
        let is_grid = pf_layout.is_grid;
        let prefetch_slice = pf_layout.prefetch().to_vec();
        drop(load_guard);
        drop(search_guard);

        // 1. Discover up to 4 collage thumbnails per visible folder in Grid view.
        if is_grid {
            let disk_cache = ops.cache();
            let mut immediate_uris: Vec<(String, Vec<String>)> = Vec::new();
            let mut to_peek: Vec<(String, Option<Vec<String>>)> = Vec::new();
            {
                let known = app_pf.folder_thumbs.peek();
                let mut inflight = app_pf
                    .folder_thumb_inflight
                    .lock()
                    .expect("folder thumb inflight");
                for e in prefetch_slice.iter().filter(|e| e.is_dir) {
                    if known.contains_key(&e.path) {
                        continue;
                    }
                    if let Some(uris) = disk_cache.folder_thumbs_get(&acct_key, &e.path) {
                        immediate_uris.push((e.path.clone(), uris));
                        continue;
                    }
                    if to_peek.len() < 24 && inflight.insert(e.path.clone()) {
                        let cached_urls =
                            ops.cached_listing(None, &e.path).ok().flatten().map(|s| {
                                s.entries
                                    .into_iter()
                                    .filter(|c| !c.is_dir)
                                    .filter_map(|c| c.thumb)
                                    .take(4)
                                    .collect()
                            });
                        to_peek.push((e.path.clone(), cached_urls));
                    }
                }
            }
            if !immediate_uris.is_empty() {
                let mut ft = app_pf.folder_thumbs;
                let mut th = app_pf.thumbs;
                let mut ft_map = ft.write();
                let mut th_map = th.write();
                for (dir_path, uris) in immediate_uris {
                    let mut keys = Vec::with_capacity(uris.len());
                    for (i, uri) in uris.into_iter().enumerate() {
                        let k = format!("disk:{dir_path}#{i}");
                        App::insert_thumb_map(&mut th_map, k.clone(), uri);
                        keys.push(k);
                    }
                    ft_map.insert(dir_path, keys);
                }
            }
            if !to_peek.is_empty() {
                let mut app_ft = app_pf.clone();
                let ops_peek = ops.clone();
                let acct_save = acct_key.clone();
                let peek_count = to_peek.len();
                *thumbs_pending.write() += peek_count;
                let remaining_dirs: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
                    std::sync::Arc::new(std::sync::Mutex::new(
                        to_peek.iter().map(|(d, _)| d.clone()).collect(),
                    ));
                let cleanup_set = app_pf.folder_thumb_inflight.clone();
                let cleanup_rem = remaining_dirs.clone();
                let cancel_outer = cancel.clone();
                spawn(async move {
                    struct DropCleanup(
                        std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
                        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                    );
                    impl Drop for DropCleanup {
                        fn drop(&mut self) {
                            let mut set = self.0.lock().expect("folder thumb inflight");
                            for d in self.1.lock().expect("remaining dirs").iter() {
                                set.remove(d);
                            }
                        }
                    }
                    let _guard = DropCleanup(cleanup_set, cleanup_rem);
                    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(2));
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(
                        String,
                        Option<Vec<(String, String)>>,
                    )>();
                    for (dir_path, cached_urls) in to_peek {
                        let ops = ops_peek.clone();
                        let sem = sem.clone();
                        let tx = tx.clone();
                        let cancel_task = cancel_outer.clone();
                        tokio::spawn(async move {
                            if cancel_task.is_cancelled() {
                                return;
                            }
                            let _permit = tokio::select! {
                                _ = cancel_task.cancelled() => return,
                                p = sem.acquire() => p,
                            };
                            let urls_res = match cached_urls {
                                Some(urls) => Ok(urls),
                                None => tokio::select! {
                                    _ = cancel_task.cancelled() => return,
                                    res = ops.list_uncached(None, &dir_path, 20) => res.map(|rows| {
                                        rows.into_iter()
                                            .filter(|c| !c.is_dir)
                                            .filter_map(|c| c.thumb)
                                            .take(4)
                                            .collect()
                                    }),
                                },
                            };
                            let result = match urls_res {
                                Ok(urls) => {
                                    let mut fetched = Vec::with_capacity(urls.len());
                                    for u in urls {
                                        if cancel_task.is_cancelled() {
                                            return;
                                        }
                                        tokio::select! {
                                            _ = cancel_task.cancelled() => return,
                                            res = ops.fetch_thumbnail(&u) => {
                                                if let Ok(uri) = res {
                                                    fetched.push((u, uri));
                                                }
                                            }
                                        }
                                    }
                                    Some(fetched)
                                }
                                Err(_) => None,
                            };
                            let _ = tx.send((dir_path, result));
                        });
                    }
                    drop(tx);
                    while let Some((dir_path, fetched)) = rx.recv().await {
                        app_ft
                            .folder_thumb_inflight
                            .lock()
                            .expect("folder thumb inflight")
                            .remove(&dir_path);
                        remaining_dirs
                            .lock()
                            .expect("remaining dirs")
                            .retain(|d| d != &dir_path);
                        if cancel_outer.is_cancelled() {
                            continue;
                        }
                        if let Some(fetched) = fetched {
                            let uris: Vec<String> =
                                fetched.iter().map(|(_, u)| u.clone()).collect();
                            disk_cache.folder_thumbs_put(&acct_save, &dir_path, &uris);
                            let mut keys = Vec::with_capacity(fetched.len());
                            {
                                let mut th = app_ft.thumbs.write();
                                for (url, uri) in fetched {
                                    App::insert_thumb_map(&mut th, url.clone(), uri);
                                    keys.push(url);
                                }
                            }
                            app_ft.folder_thumbs.write().insert(dir_path, keys);
                        }
                    }
                    let cur = *thumbs_pending.peek();
                    thumbs_pending.set(cur.saturating_sub(peek_count));
                });
            }
        }

        // 2. Prefetch inline thumbnails for visible media entries (and folder collage thumbnails
        //    in Grid view), capped at 120 uncached URLs per window, 6 concurrent fetches.
        let prefer_hi = is_grid && pf_layout.tile_px >= 160;
        let mut to_fetch: Vec<String> = Vec::new();
        {
            let cached = app_pf.thumbs.peek();
            let folder_map = app_pf.folder_thumbs.peek();
            let mut inflight = app_pf.thumb_inflight.lock().expect("thumb inflight");
            for e in prefetch_slice.iter() {
                if to_fetch.len() >= 120 {
                    break;
                }
                if e.is_dir && is_grid {
                    if let Some(urls) = folder_map.get(&e.path) {
                        for url in urls {
                            if to_fetch.len() >= 120 {
                                break;
                            }
                            if !cached.contains_key(url) && inflight.insert(url.clone()) {
                                to_fetch.push(url.clone());
                            }
                        }
                    }
                    continue;
                }
                let url = if prefer_hi {
                    e.preview.as_ref().or(e.thumb.as_ref())
                } else {
                    e.thumb.as_ref()
                };
                if let Some(url) = url
                    && !cached.contains_key(url)
                    && inflight.insert(url.clone())
                {
                    to_fetch.push(url.clone());
                }
            }
        }
        if !to_fetch.is_empty() {
            let mut app_thumbs = app_pf.clone();
            let total = to_fetch.len();
            *thumbs_pending.write() += total;
            let remaining_urls: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
                std::sync::Arc::new(std::sync::Mutex::new(to_fetch.clone()));
            let cleanup_set = app_pf.thumb_inflight.clone();
            let cleanup_rem = remaining_urls.clone();
            let cancel_outer = cancel;
            spawn(async move {
                struct DropCleanup(
                    std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
                    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
                );
                impl Drop for DropCleanup {
                    fn drop(&mut self) {
                        let mut set = self.0.lock().expect("thumb inflight");
                        for u in self.1.lock().expect("remaining urls").iter() {
                            set.remove(u);
                        }
                    }
                }
                let _guard = DropCleanup(cleanup_set, cleanup_rem);
                let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(6));
                let (tx, mut rx) =
                    tokio::sync::mpsc::unbounded_channel::<(String, Option<String>)>();
                for url in to_fetch {
                    let ops = ops.clone();
                    let sem = sem.clone();
                    let tx = tx.clone();
                    let cancel_task = cancel_outer.clone();
                    tokio::spawn(async move {
                        if cancel_task.is_cancelled() {
                            return;
                        }
                        let _permit = tokio::select! {
                            _ = cancel_task.cancelled() => return,
                            p = sem.acquire() => p,
                        };
                        let uri = tokio::select! {
                            _ = cancel_task.cancelled() => return,
                            res = ops.fetch_thumbnail(&url) => res.ok(),
                        };
                        let _ = tx.send((url, uri));
                    });
                }
                drop(tx);
                let mut done = 0usize;
                let mut batch: Vec<(String, String)> = Vec::new();
                while let Some((url, uri)) = rx.recv().await {
                    done += 1;
                    app_thumbs
                        .thumb_inflight
                        .lock()
                        .expect("thumb inflight")
                        .remove(&url);
                    remaining_urls
                        .lock()
                        .expect("remaining urls")
                        .retain(|u| u != &url);
                    if cancel_outer.is_cancelled() {
                        continue;
                    }
                    // Record empty string on failure so expired/missing URLs are never retried in a loop.
                    batch.push((url, uri.unwrap_or_default()));
                    if (batch.len() >= 8 || done == total) && !batch.is_empty() {
                        let mut map = app_thumbs.thumbs.write();
                        for (u, data) in batch.drain(..) {
                            App::insert_thumb_map(&mut map, u, data);
                        }
                    }
                }
                let cur = *thumbs_pending.peek();
                thumbs_pending.set(cur.saturating_sub(total));
            });
        }
    });

    // Navigating, or any drive refresh, leaves search: results are a picture of one ask,
    // and a stale one must not linger over a changed drive — the listing-cache rule. The
    // effect subscribes to path and epoch only; setting the search state itself never
    // re-runs it (the state is peeked, not read).
    let mut search_eff = search;
    let mut selection_eff = selection;
    let path_eff = path;
    let epoch_eff = epoch;
    use_effect(move || {
        let _ = path_eff();
        let _ = epoch_eff();
        if !matches!(&*search_eff.peek(), Search::Idle) {
            search_eff.set(Search::Idle);
            selection_eff.write().clear();
        }
    });

    // Navigating clears the local filter: it narrows one folder, not the next. A refresh
    // (epoch) deliberately keeps it — the user's filter survives a re-list of the same
    // folder. Subscribed to path only; the filter itself is peeked, never read.
    let mut filter_eff = filter;
    let path_nav = path;
    use_effect(move || {
        let _ = path_nav();
        if !filter_eff.peek().is_empty() {
            filter_eff.set(String::new());
        }
    });

    // Leaving a folder refreshes it behind you: one quiet background re-list of the path
    // just left, updating only its cache entry — so going back paints fresh bytes, not a
    // stale picture. No epoch bump, no selection touch; a failed refresh changes nothing
    // (the cache keeps its old entry). The previous path is peeked, so recording it never
    // re-triggers this effect.
    let mut prev_path = use_signal(|| path.peek().clone());
    let path_prev = path;
    let ops_prev = app.ops;
    let app_prev = app.clone();
    use_effect(move || {
        let now = path_prev();
        let old = prev_path.peek().clone();
        if now == old {
            return;
        }
        prev_path.set(now);
        // `bump_drive_until_renamed` already polls this parent uncached until the rename settles;
        // skipping the background write-through prevents caching the pre-rename parent listing.
        if app_prev.is_recently_renamed_parent(&old) {
            return;
        }
        let Some(ops) = ops_prev.peek().clone() else {
            return;
        };
        spawn(async move {
            // One quiet re-list of the folder just left, and nothing else: no epoch bump, no
            // selection touch, and a failed refresh changes nothing. Core writes the result through
            // the store as it lists, so going back paints fresh bytes with no second hand on the
            // cache here — one write rule, in one place.
            let _ = ops.list(None, &old, 1000).await;
        });
    });

    let app_search = app.clone();
    let mut run_search = move || {
        let key = search_key.peek().trim().to_string();
        if key.is_empty() {
            return;
        }
        let Some(ops) = app_search.ops() else { return };
        let only_folders = folders_only();
        selection.write().clear();
        // The derivation goes on screen *before* the walk runs, with its coverage named: rows from
        // cached folders are an answer while the ask is still in flight, and the user should not
        // watch a spinner for what the store already holds.
        let ask = terabox_core::ops::SearchQuery {
            key: key.clone(),
            dir: "/".to_string(),
            recursive: true,
            folders_only: only_folders,
            limit: 200,
        };
        let derived = ops.cached_search(None, &ask).ok().flatten();
        if let Some(derived) = &derived {
            // Young and covering, or twenty minutes old: either way the rows the store can derive
            // go on screen now, and the walk updates them when it lands. The no-ask tier is core's
            // decision, made in `read_search` below — this face paints what it has and asks.
            search.set(Search::Ready {
                key: key.clone(),
                folders_only: only_folders,
                rows: derived.entries.clone(),
                report: None,
                source: Some(derived_head(derived)),
            });
        } else {
            search.set(Search::Loading);
        }
        let app = app_search.clone();
        spawn(async move {
            // The whole drive, recursive, the CLI's default cap: one bounded ask, core decides the
            // pages and says when it stopped short. Folders-only rides the walk, so the cap counts
            // folders, not entries seen.
            // The window shows the walk as a spinner, so a wait needs no line of its own here —
            // unlike a terminal, where the cursor would otherwise sit still for seconds. Core
            // composes the sentence either way; only the CLI's face prints it.
            let read = ops
                .read_search(None, &ask, false, &terabox_core::progress::silent())
                .await;
            match read {
                Ok(read) => {
                    // Three ways this lands, and the rows follow the source rather than the other
                    // way round: falling back to the cached rows whenever the live answer was empty
                    // would put the store's picture under the walk's "nothing in the drive matched"
                    // sentence — a claim about the drive printed over rows that came from here.
                    let cached_rows = || {
                        read.cache
                            .cached
                            .clone()
                            .map(|block| block.entries)
                            .unwrap_or_default()
                    };
                    let (rows, source) = match (&read.cache, read.cache.refusal.as_ref()) {
                        (_, Some(refusal)) => {
                            let head = read
                                .cache
                                .cached
                                .as_ref()
                                .map(|block| format!("{} — {refusal}", derived_head_of(block)))
                                .unwrap_or_else(|| refusal.clone());
                            (cached_rows(), Some(head))
                        }
                        // The no-ask tier: young, complete, and nothing was asked. The rows are the
                        // store's and the line says so, because a search that came back in no time
                        // at all is otherwise indistinguishable from one the drive answered.
                        (cache, None) if !cache.asked => {
                            let head = cache
                                .cached
                                .as_ref()
                                .map(|block| {
                                    format!("{} — nothing was asked", derived_head_of(block))
                                })
                                .unwrap_or_default();
                            (cached_rows(), Some(head))
                        }
                        // The drive answered: its rows, its own empty state. Where the store also
                        // had rows to show first, the difference between the two is named rather
                        // than left for the user to notice in a repaint.
                        (cache, None) => {
                            let head = match (cache.diff, cache.served()) {
                                (Some(diff), true) if !diff.empty() => Some(format!(
                                    "the drive's own answer · +{} the cache did not have · {} cached rows no longer match",
                                    diff.added, diff.gone
                                )),
                                (Some(_), true) => Some(
                                    "the drive's own answer · unchanged since the cache"
                                        .to_string(),
                                ),
                                _ => None,
                            };
                            (read.report.entries.clone(), head)
                        }
                    };
                    search.set(Search::Ready {
                        key,
                        folders_only: only_folders,
                        rows,
                        // The walk's report is shown only when the walk produced what is on screen.
                        // Handing it over alongside cached rows would let the empty state print the
                        // drive's "nothing in the drive matched" sentence under a picture of this
                        // install's listings — the one claim the whole feature exists to avoid.
                        report: if source.is_some() {
                            None
                        } else {
                            Some(read.report)
                        },
                        source,
                    });
                }
                Err(e) => {
                    // A refusal with a derivation in hand is not an error card: core answered it as
                    // a served read, so anything reaching here had nothing cached to show.
                    search.set(Search::Error(e.to_string(), e.hint().map(str::to_string)));
                    app.fail(&e);
                }
            }
        });
    };
    let mut run_search_btn = run_search.clone();
    let mut run_search_retry = run_search.clone();

    let app_up = app.clone();
    let path_up = path;
    let app_updir = app.clone();
    let path_updir = path;
    let mut app_dl = app.clone();
    let path_dl = path;
    let mut app_newfolder = app.clone();
    let path_newfolder = path;
    let app_refresh = app.clone();

    let app_count = app.clone();
    let start_count = move |target: String| {
        let Some(ops) = app_count.ops() else { return };
        if let CountState::Running { cancel, .. } = &*count.peek() {
            cancel.cancel();
        }
        let cancel = CancellationToken::new();
        count.set(CountState::Running {
            path: target.clone(),
            cancel: cancel.clone(),
        });
        let app = app_count.clone();
        spawn(async move {
            match ops.count_folder(None, &target, &cancel).await {
                Ok(res) => count.set(CountState::Ready(res)),
                Err(TeraBoxError::Cancelled) => {}
                Err(e) => {
                    count.set(CountState::Idle);
                    app.fail(&e);
                }
            }
        });
    };
    let mut start_count_head = start_count.clone();
    let mut start_count_sel = start_count;
    let path_count = path;
    let counting_here =
        matches!(&*count.read(), CountState::Running { path: p, .. } if p == &path());

    rsx! {
        div { class: "view-head",
            div { class: "crumbs",
                {
                    let app_back = app.clone();
                    let app_fwd = app.clone();
                    let can_back = app.can_drive_back();
                    let can_fwd = app.can_drive_forward();
                    rsx! {
                        button {
                            class: "btn btn-icon btn-sm btn-ghost",
                            disabled: !can_back,
                            onclick: move |_| { app_back.drive_back(); },
                            Icon { name: "chevron-left", size: 15 }
                        }
                        button {
                            class: "btn btn-icon btn-sm btn-ghost",
                            disabled: !can_fwd,
                            onclick: move |_| { app_fwd.drive_forward(); },
                            Icon { name: "chevron-right", size: 15 }
                        }
                    }
                }
                {breadcrumbs(&path(), &app)}
                if is_loading {
                    span { class: "crumbs-loading",
                        Spinner { size: 13 }
                        span { "Loading…" }
                    }
                }
            }
            div { class: "head-actions",
                Btn {
                    kind: BtnKind::Ghost,
                    icon: Some("hash"),
                    small: true,
                    busy: counting_here,
                    onclick: move |_| start_count_head(path_count()),
                    "Count"
                }
                Btn {
                    kind: BtnKind::Ghost,
                    icon: Some("download"),
                    small: true,
                    onclick: move |_| {
                        app_dl.modal.set(Modal::Download {
                            title: "Download folder".to_string(),
                            source: path_dl(),
                            is_dir: true,
                            is_share: false,
                        });
                    },
                    "This folder"
                }
                Btn {
                    icon: Some("folder"),
                    small: true,
                    onclick: move |_| {
                        app_newfolder.modal.set(Modal::NewFolder { parent: path_newfolder() });
                    },
                    "New folder"
                }
                Btn {
                    icon: Some("upload"),
                    small: true,
                    onclick: move |_| {
                        let mut app = app_up.clone();
                        let to = path_up();
                        spawn(async move {
                            let files = opsx::pick_files().await;
                            if !files.is_empty() {
                                app.modal.set(Modal::Upload {
                                    files: files.iter().map(|p| p.display().to_string()).collect(),
                                    to,
                                });
                            }
                        });
                    },
                    "Upload"
                }
                IconBtn {
                    icon: "open-folder",
                    onclick: move |_| {
                        let mut app = app_updir.clone();
                        let to = path_updir();
                        spawn(async move {
                            if let Some(dir) = opsx::pick_folder().await {
                                app.modal.set(Modal::Upload {
                                    files: vec![dir.display().to_string()],
                                    to,
                                });
                            }
                        });
                    },
                }
                Btn {
                    kind: BtnKind::Ghost,
                    icon: Some("refresh"),
                    small: true,
                    busy: is_loading,
                    // Refresh is the one gesture that means *ask*: whatever the store holds, and
                    // whatever its age, the drive answers this click.
                    onclick: move |_| app_refresh.refresh_drive_live(),
                    "Refresh"
                }
            }
        }

        div { class: "drive-search",
            div { class: "segmented",
                button {
                    class: "seg", class: if scope() == Scope::Folder { "on" },
                    onclick: move |_| {
                        scope.set(Scope::Folder);
                        // Back to the folder: results are a picture of one ask, and this
                        // scope means the painted listing again.
                        search.set(Search::Idle);
                    },
                    "This folder"
                }
                button {
                    class: "seg", class: if scope() == Scope::Drive { "on" },
                    onclick: move |_| scope.set(Scope::Drive),
                    "Whole drive"
                }
            }
            if scope() == Scope::Folder {
                div { class: "segmented",
                    for chip in [TypeFilter::All, TypeFilter::Folders, TypeFilter::Files, TypeFilter::Media] {
                        {
                            let active = type_filter() == chip;
                            let chip_class = if active { "seg on" } else { "seg" };
                            rsx! {
                                button {
                                    class: "{chip_class}",
                                    onclick: move |_| type_filter.set(chip),
                                    "{chip.label()}"
                                }
                            }
                        }
                    }
                }
                div { style: "flex: 1 1 11rem; min-width: 0",
                    TextInput { value: filter, placeholder: "Filter this folder…" }
                }
                if !filter().is_empty() || type_filter() != TypeFilter::All {
                    IconBtn {
                        icon: "x",
                        onclick: move |_| {
                            filter.set(String::new());
                            type_filter.set(TypeFilter::All);
                        }
                    }
                    span { class: "search-count", "{prepared.len()} of {painted.len()}" }
                }
            } else {
                div { style: "flex: 1 1 11rem; min-width: 0",
                    TextInput {
                        value: search_key,
                        placeholder: "Search the whole drive…",
                        onenter: Callback::new(move |_| run_search()),
                    }
                }
                Check { checked: folders_only, label: "Folders only".to_string() }
                Btn { small: true, onclick: move |_| run_search_btn(), "Search" }
                if !matches!(&*search.read(), Search::Idle) {
                    IconBtn { icon: "x", onclick: move |_| search.set(Search::Idle) }
                }
            }
        }

        if selected.is_empty() {
            {
                let thumbs_busy = thumbs_pending() > 0;
                rsx! {
                    div { class: "selbar idle",
                        if is_loading {
                            span { class: "selbar-loading",
                                Spinner { size: 13 }
                                span { "Loading {path()}…" }
                            }
                        } else if thumbs_busy {
                            span { class: "selbar-loading",
                                Spinner { size: 12 }
                                span { "Loading thumbnails…" }
                            }
                        } else {
                            span { class: "selbar-hint", "Click to select · double-click to open" }
                        }
                div { class: "selbar-actions",
                    {
                        let mut app_dupes = app.clone();
                        let dir_dupes = path();
                        let entries_dupes = painted.clone();
                        let no_files = !painted.iter().any(|e| !e.is_dir);
                        rsx! {
                            Btn {
                                kind: BtnKind::Ghost,
                                small: true,
                                icon: Some("copy"),
                                disabled: no_files,
                                onclick: move |_| app_dupes.modal.set(Modal::Dupes {
                                    dir: dir_dupes.clone(),
                                    entries: entries_dupes.clone(),
                                }),
                                "Find dupes"
                            }
                        }
                    }
                    if view_mode() == ViewMode::Grid {
                        {
                            let app_tminus = app.clone();
                            let app_tplus = app.clone();
                            rsx! {
                                div { class: "scale-ctl",
                                    button {
                                        class: "scale-btn",
                                        onclick: move |_| {
                                            let next = tile_size().saturating_sub(32).max(96);
                                            tile_size.set(next);
                                            app_tminus.set_drive_tile_size(next);
                                        },
                                        "−"
                                    }
                                    span { class: "scale-val", "{tile_size()}px" }
                                    button {
                                        class: "scale-btn",
                                        onclick: move |_| {
                                            let next = (tile_size() + 32).min(320);
                                            tile_size.set(next);
                                            app_tplus.set_drive_tile_size(next);
                                        },
                                        "+"
                                    }
                                }
                            }
                        }
                    }
                    {
                        let app_vlist = app.clone();
                        let app_vgrid = app.clone();
                        rsx! {
                            div { class: "segmented",
                                button {
                                    class: "seg",
                                    class: if view_mode() == ViewMode::List { "on" },
                                    style: "padding: 0.25rem 0.5rem; display: flex; align-items: center",
                                    onclick: move |_| {
                                        view_mode.set(ViewMode::List);
                                        app_vlist.set_drive_view_mode(ViewMode::List.as_str());
                                    },
                                    Icon { name: "list", size: 14 }
                                }
                                button {
                                    class: "seg",
                                    class: if view_mode() == ViewMode::Grid { "on" },
                                    style: "padding: 0.25rem 0.5rem; display: flex; align-items: center",
                                    onclick: move |_| {
                                        view_mode.set(ViewMode::Grid);
                                        app_vgrid.set_drive_view_mode(ViewMode::Grid.as_str());
                                    },
                                    Icon { name: "grid", size: 14 }
                                }
                            }
                        }
                    }
                }
            }
                }
            }
        } else {
            div { class: "selbar",
                span { class: "selbar-count", "{selected.len()} selected" }
                div { class: "selbar-actions",
                    {
                        let mut app = app.clone();
                        let entries = entries.clone();
                        let selected = selected.clone();
                        rsx! {
                            Btn {
                                small: true,
                                icon: Some("download"),
                                onclick: move |_| {
                                    // One ops call per source, as the CLI: core's `get` takes
                                    // one path, so a batch is one run per entry.
                                    for p in selected.iter() {
                                        let is_dir = entries.iter().find(|e| &e.path == p).map(|e| e.is_dir).unwrap_or(false);
                                        opsx::download(&app, p.clone(), is_dir, false, opsx::default_download_dir_for(&app), false, false);
                                    }
                                    app.view.set(crate::state::View::Transfers);
                                },
                                "Download"
                            }
                        }
                    }
                    {
                        let mut app = app.clone();
                        let selected = selected.clone();
                        rsx! {
                            Btn {
                                small: true,
                                icon: Some("link"),
                                onclick: move |_| app.modal.set(Modal::ShareCreate { paths: selected.clone() }),
                                "Share"
                            }
                        }
                    }
                    if selected.len() == 1 {
                        {
                            let sel_path = selected[0].clone();
                            let sel_is_dir = entries
                                .iter()
                                .find(|e| e.path == sel_path)
                                .is_some_and(|e| e.is_dir);
                            let mut app = app.clone();
                            let rename_path = sel_path.clone();
                            let count_path = sel_path;
                            rsx! {
                                if sel_is_dir {
                                    Btn {
                                        small: true,
                                        icon: Some("hash"),
                                        onclick: move |_| start_count_sel(count_path.clone()),
                                        "Count"
                                    }
                                }
                                Btn {
                                    small: true,
                                    onclick: move |_| app.modal.set(Modal::Rename { path: rename_path.clone() }),
                                    "Rename"
                                }
                            }
                        }
                    }
                    {
                        let mut app = app.clone();
                        let selected = selected.clone();
                        rsx! {
                            Btn {
                                small: true,
                                icon: Some("arrow-right"),
                                onclick: move |_| app.modal.set(Modal::Move { paths: selected.clone() }),
                                "Move"
                            }
                        }
                    }
                    {
                        let mut app = app.clone();
                        let selected = selected.clone();
                        rsx! {
                            Btn {
                                small: true,
                                icon: Some("copy"),
                                onclick: move |_| app.modal.set(Modal::Copy { paths: selected.clone() }),
                                "Copy"
                            }
                        }
                    }
                    {
                        let mut app = app.clone();
                        let selected = selected.clone();
                        rsx! {
                            Btn {
                                small: true,
                                kind: BtnKind::Danger,
                                icon: Some("trash"),
                                onclick: move |_| app.modal.set(Modal::Delete { paths: selected.clone() }),
                                "Delete"
                            }
                        }
                    }
                    Btn { small: true, kind: BtnKind::Ghost, onclick: move |_| selection.write().clear(), "Clear" }
                }
            }
        }

        match &*count.read() {
            CountState::Idle => rsx! {},
            CountState::Running { path: target, cancel } => {
                let target = target.clone();
                let cancel = cancel.clone();
                rsx! {
                    div { class: "count-bar",
                        span { style: "color: var(--sky); display: flex", Spinner { size: 14 } }
                        span { "Counting " span { class: "mono", "{target}" } "…" }
                        div { class: "count-bar-actions",
                            Btn {
                                small: true,
                                kind: BtnKind::Ghost,
                                onclick: move |_| {
                                    cancel.cancel();
                                    count.set(CountState::Idle);
                                },
                                "Cancel"
                            }
                        }
                    }
                }
            }
            CountState::Ready(res) => {
                let target = res.path.clone();
                let files_n = res.files;
                let folders_n = res.folders;
                let bytes_s = fmt::bytes(res.bytes);
                let unread = res.failures.len();
                rsx! {
                    div { class: "count-bar",
                        span { style: "color: var(--sky); display: flex", Icon { name: "hash", size: 15 } }
                        span {
                            span { class: "mono", "{target}" }
                            " · {files_n} file(s) · {folders_n} folder(s) · {bytes_s}"
                        }
                        if unread > 0 {
                            span { class: "badge coral", "{unread} folder(s) unread" }
                        }
                        div { class: "count-bar-actions",
                            IconBtn {
                                icon: "x",
                                onclick: move |_| count.set(CountState::Idle),
                            }
                        }
                    }
                }
            }
        }

        match &*search.read() {
            Search::Loading => rsx! {
                div { class: "empty",
                    Spinner { size: 28 }
                    div { class: "empty-sub", "Searching the drive…" }
                }
            },
            Search::Ready { key, folders_only, rows, report, source } => {
                // `rows` is what is on screen and `report` is what the drive said; they differ only
                // when the store answered. `n` therefore counts the rows, and `seen` the asks.
                let n = rows.len();
                let seen = report.as_ref().map(|r| r.seen).unwrap_or(0);
                let folders = *folders_only;
                let key = key.clone();
                let note = match report.as_ref().and_then(|r| r.reason) {
                    Some("limit") => "More matches may remain — narrow the key.".to_string(),
                    Some("page-cap") => format!(
                        "The request budget was reached ({seen} matches asked); not every match was asked for."
                    ),
                    // A refusal is neither bound: the rows above are what the server gave before it
                    // stopped answering, and the only remedy is time. Core wrote the sentence.
                    Some("rate-limited") => format!(
                        "{} — the walk stopped at page {} of {}.",
                        report
                            .as_ref()
                            .and_then(|r| r.stopped_by.as_deref())
                            .unwrap_or("api/search is rate-limited"),
                        report.as_ref().map(|r| r.pages).unwrap_or(0),
                        terabox_core::ops::SEARCH_MAX_PAGES,
                    ),
                    // No report at all: these rows came from the store, and the source line above
                    // already said so. "More matches may remain" would be the walk's claim, not
                    // this one's.
                    None => source.clone().unwrap_or_else(|| "More matches may remain.".to_string()),
                    _ => "More matches may remain.".to_string(),
                };
                // The empty state says what was asked, hoisted out of the rsx (the alpha
                // workaround): seen == 0 is the server's own verified "nothing matched";
                // seen > 0 means matches were asked past and none kept — a folders-only
                // walk names the count, and a capped walk admits folders may remain unasked.
                // With no report there was no walk: the store had nothing to derive either, and
                // that is the sentence to say.
                let (empty_title, empty_sub) = if report.is_none() {
                    // Nothing was asked, or the ask was refused and the store answered: the empty
                    // case is a statement about the listings on hand, never about the drive.
                    (
                        "Nothing cached here".to_string(),
                        format!("No cached listing under this scope matches “{key}”."),
                    )
                } else if seen == 0 {
                    (
                        "No matches".to_string(),
                        format!("Nothing in the drive matched “{key}”."),
                    )
                } else if folders {
                    let mut sub = format!("No folders among the {seen} matches asked.");
                    if report.as_ref().is_some_and(|r| r.truncated) {
                        sub.push_str(
                            " The budget stopped the walk — folder matches may remain unasked.",
                        );
                    }
                    ("No folders found".to_string(), sub)
                } else {
                    (
                        "Nothing kept".to_string(),
                        format!("Nothing kept among the {seen} matches asked."),
                    )
                };
                // A refusal that found nothing in the drive to add is not a walk bound: the note
                // above carries core's own sentence, and the source line carries the store's age.
                let truncated = report.as_ref().is_some_and(|r| r.truncated);
                rsx! {
                    div { class: "search-head",
                        span { class: "search-count", "{n} match(es) for “{key}”" }
                        // The rows on screen may be the store's while the walk is still running, so
                        // the source line is shown for them as well as for a refusal — a user who
                        // sees an answer in half a second must be able to tell which half it came
                        // from.
                        if let Some(source) = source.clone() {
                            span { class: "tree-note", "{source}" }
                        }
                        if truncated {
                            span { class: "tree-note", "{note}" }
                        }
                        Btn {
                            small: true,
                            kind: BtnKind::Ghost,
                            icon: Some("chevron-left"),
                            onclick: move |_| search.set(Search::Idle),
                            "Back to folder"
                        }
                    }
                    if n == 0 {
                        Empty {
                            icon: "info",
                            title: empty_title,
                            sub: empty_sub,
                        }
                    } else {
                        div { class: "table-wrap",
                            div { class: "thead",
                                span { class: "c-check" }
                                span { class: "c-name", "Name" }
                                span { class: "c-size", "Size" }
                                span { class: "c-date", "Modified" }
                                span { class: "c-actions" }
                            }
                            {
                                let search_preview_items: Vec<crate::state::PreviewItem> = rows
                                    .iter()
                                    .filter_map(|e| {
                                        let preview_url = e.preview.as_ref()?;
                                        Some(crate::state::PreviewItem {
                                            name: e.name.clone(),
                                            path: e.path.clone(),
                                            size: e.size,
                                            mtime: e.mtime,
                                            preview_url: preview_url.clone(),
                                            is_video: fmt::is_video(&e.name),
                                            share_link: None,
                                        })
                                    })
                                    .collect();
                                rsx! {
                                    for entry in rows.clone() {
                                        {row(&app, entry, &selected, selection, true, &search_preview_items)}
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Search::Error(msg, hint) => {
                let msg = msg.clone();
                let hint = hint.clone();
                rsx! {
                    Empty {
                        icon: "alert",
                        title: "Couldn't search the drive".to_string(),
                        sub: match hint { Some(h) => format!("{msg} — {h}"), None => msg },
                        Btn { icon: Some("refresh"), onclick: move |_| run_search_retry(), "Retry" }
                    }
                }
            }
            Search::Idle => if dir_stale {
                // Navigating to a new folder whose listing is still in flight: show its cached
                // picture if one exists, otherwise skeleton rows — never freeze on the old folder.
                if painted.is_empty() {
                    rsx! {
                        div { class: "table-wrap",
                            SortHead { sort_key: sort_key, sort_desc: sort_desc, name_natural: name_natural }
                            SkeletonRows { n: 9 }
                        }
                    }
                } else {
                    rsx! {
                        {render_virtual_listing(&app, &layout, &selected, selection, sort_key, sort_desc, name_natural, viewport)}
                    }
                }
            } else {
            match &*load.read() {
            Some(l) if l.rows().is_some_and(|r| r.is_empty()) => {
                let to = path();
                let is_cached = source_note.is_some();
                let app_up = app.clone();
                let app_ref = app.clone();
                let sub = if is_cached {
                    "This cached listing has no entries — refresh to check the drive again."
                } else {
                    "Upload files into this folder — the drive creates it if it is missing."
                };
                rsx! {
                    if let Some(note) = source_note.clone() {
                        div { class: "tree-note", "{note}" }
                    }
                    Empty {
                        icon: "open-folder",
                        title: "Nothing here yet".to_string(),
                        sub: sub.to_string(),
                        div { style: "display: flex; gap: 8px; flex-wrap: wrap; justify-content: center",
                            if is_cached {
                                Btn {
                                    icon: Some("refresh"),
                                    onclick: move |_| app_ref.refresh_drive_live(),
                                    "Refresh"
                                }
                            }
                            Btn {
                                kind: BtnKind::Primary,
                                icon: Some("upload"),
                                onclick: move |_| {
                                    let mut app = app_up.clone();
                                    let to = to.clone();
                                    spawn(async move {
                                        let files = opsx::pick_files().await;
                                        if !files.is_empty() {
                                            app.modal.set(Modal::Upload {
                                                files: files.iter().map(|p| p.display().to_string()).collect(),
                                                to,
                                            });
                                        }
                                    });
                                },
                                "Upload files"
                            }
                        }
                    }
                }
            },
            Some(l) if prepared.is_empty() && !l.rows().is_some_and(|r| r.is_empty()) => {
                // The folder has entries but the filter hides them all: say so, and
                // offer the way back — an empty table would look like a broken listing.
                let needle = filter().trim().to_string();
                let active_type = type_filter();
                let empty_sub = if needle.is_empty() && active_type != TypeFilter::All {
                    format!("No {} in this folder.", active_type.label().to_lowercase())
                } else {
                    format!("Nothing in this folder matches “{needle}”.")
                };
                rsx! {
                    Empty {
                        icon: "info",
                        title: "No matches".to_string(),
                        sub: empty_sub,
                        Btn {
                            icon: Some("x"),
                            onclick: move |_| {
                                filter.set(String::new());
                                type_filter.set(TypeFilter::All);
                            },
                            "Clear filter"
                        }
                    }
                }
            }
            Some(l) if l.rows().is_some() => rsx! {
                // A picture from the store says so above the rows, not in a colour the user has to
                // already understand: the age, and the refusal when there was one.
                if let Some(note) = source_note.clone() {
                    div { class: "tree-note", "{note}" }
                }
                {render_virtual_listing(&app, &layout, &selected, selection, sort_key, sort_desc, name_natural, viewport)}
            },
            Some(Load::Error(msg, hint, auth)) => {
                let msg = msg.clone();
                let hint = hint.clone();
                let auth = *auth;
                let cur = path();
                let has_parent = cur != "/";
                let parent_dir = fmt::parent(&cur);
                let mut app_acct = app.clone();
                let app_retry = app.clone();
                let app_parent = app.clone();
                rsx! {
                    Empty {
                        icon: "alert",
                        title: "Couldn't list this folder".to_string(),
                        sub: match hint { Some(h) => format!("{msg} — {h}"), None => msg },
                        if auth {
                            Btn {
                                kind: BtnKind::Primary,
                                icon: Some("user"),
                                onclick: move |_| app_acct.view.set(crate::state::View::Accounts),
                                "Sign in"
                            }
                        } else {
                            div { style: "display: flex; gap: 8px; flex-wrap: wrap; justify-content: center",
                                Btn {
                                    icon: Some("refresh"),
                                    onclick: move |_| app_retry.refresh_drive_live(),
                                    "Retry"
                                }
                                if has_parent {
                                    Btn {
                                        kind: BtnKind::Ghost,
                                        icon: Some("chevron-left"),
                                        onclick: move |_| app_parent.navigate_drive(parent_dir.clone()),
                                        "Parent folder"
                                    }
                                }
                            }
                        }
                    }
                }
            }
            _ => {
                // What the store holds while the fresh list runs, under the same display
                // state — the rows keep their order when the fetch lands.
                if painted.is_empty() {
                    rsx! {
                        div { class: "table-wrap",
                            SortHead { sort_key: sort_key, sort_desc: sort_desc, name_natural: name_natural }
                            SkeletonRows { n: 9 }
                        }
                    }
                } else {
                    rsx! {
                        {render_virtual_listing(&app, &layout, &selected, selection, sort_key, sort_desc, name_natural, viewport)}
                    }
                }
            }
            }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_virtual_listing(
    app: &App,
    layout: &DriveLayout,
    selected: &[String],
    selection: Signal<Vec<String>>,
    sort_key: Signal<SortKey>,
    sort_desc: Signal<bool>,
    name_natural: Signal<bool>,
    mut viewport: Signal<(f64, f64, f64)>,
) -> Element {
    let row_h = layout.row_h;
    let v_top_px = layout.v_top_px;
    let v_bot_px = layout.v_bot_px;
    let is_grid = layout.is_grid;
    let tile_px = layout.tile_px;
    let tile_h = layout.tile_h;
    let visible_slice = layout.visible();
    let preview_items: Vec<crate::state::PreviewItem> = layout
        .entries
        .iter()
        .filter_map(|e| {
            let preview_url = e.preview.as_ref()?;
            Some(crate::state::PreviewItem {
                name: e.name.clone(),
                path: e.path.clone(),
                size: e.size,
                mtime: e.mtime,
                preview_url: preview_url.clone(),
                is_video: fmt::is_video(&e.name),
                share_link: None,
            })
        })
        .collect();
    rsx! {
        div {
            class: "table-wrap",
            onscroll: move |evt| {
                let st = evt.scroll_top();
                let cw = evt.client_width() as f64;
                let ch = evt.client_height() as f64;
                let (pst, pcw, pch) = *viewport.peek();
                if (st - pst).abs() >= row_h * 0.5 || (cw - pcw).abs() >= 1.0 || (ch - pch).abs() >= 1.0 {
                    viewport.set((st, cw.max(320.0), ch.max(240.0)));
                }
            },
            SortHead { sort_key: sort_key, sort_desc: sort_desc, name_natural: name_natural }
            if v_top_px > 0.0 {
                div { style: "height: {v_top_px:.0}px; flex-shrink: 0" }
            }
            if is_grid {
                div { class: "tile-grid",
                    for entry in visible_slice.iter().cloned() {
                        {tile(app, entry, selected, selection, tile_px, tile_h, &preview_items)}
                    }
                }
            } else {
                for entry in visible_slice.iter().cloned() {
                    {row(app, entry, selected, selection, false, &preview_items)}
                }
            }
            if v_bot_px > 0.0 {
                div { style: "height: {v_bot_px:.0}px; flex-shrink: 0" }
            }
        }
    }
}

/// The listing's column headers as sort controls: the active column carries a plain
/// unicode direction marker. The props are plain signals (Copy), so nothing computed
/// crosses a component prop and the alpha renderer's keyed-loop workaround stays moot.
#[component]
fn SortHead(
    mut sort_key: Signal<SortKey>,
    sort_desc: Signal<bool>,
    mut name_natural: Signal<bool>,
) -> Element {
    let app = use_context::<App>();
    let app_name = app.clone();
    let app_nat = app.clone();
    let app_size = app.clone();
    let app_date = app.clone();
    let active = sort_key();
    let desc = sort_desc();
    let natural = name_natural();
    let name_arrow = sort_arrow(SortKey::Name, active, desc);
    let size_arrow = sort_arrow(SortKey::Size, active, desc);
    let date_arrow = sort_arrow(SortKey::Modified, active, desc);
    let mode_label = if natural { "natural" } else { "lexi" };
    rsx! {
        div { class: "thead",
            span { class: "c-check" }
            div { class: "c-name",
                button {
                    class: "th-btn",
                    onclick: move |_| set_sort(&app_name, sort_key, sort_desc, SortKey::Name),
                    "Name"
                    span { "{name_arrow}" }
                }
                button {
                    class: "th-pill",
                    class: if active == SortKey::Name { "on" },
                    onclick: move |_| {
                        let next_nat = !name_natural();
                        name_natural.set(next_nat);
                        app_nat.set_drive_natural_sort(next_nat);
                        sort_key.set(SortKey::Name);
                        app_nat.set_drive_sort(SortKey::Name.as_str(), sort_desc());
                    },
                    "{mode_label}"
                }
            }
            button {
                class: "c-size th-btn",
                onclick: move |_| set_sort(&app_size, sort_key, sort_desc, SortKey::Size),
                "Size"
                span { "{size_arrow}" }
            }
            button {
                class: "c-date th-btn",
                onclick: move |_| set_sort(&app_date, sort_key, sort_desc, SortKey::Modified),
                "Modified"
                span { "{date_arrow}" }
            }
            span { class: "c-actions" }
        }
    }
}

/// The usual column contract: clicking the active key flips direction, a new key starts
/// ascending.
fn set_sort(app: &App, mut key: Signal<SortKey>, mut desc: Signal<bool>, clicked: SortKey) {
    let next_desc = if key() == clicked {
        let d = !desc();
        desc.set(d);
        d
    } else {
        key.set(clicked);
        desc.set(false);
        false
    };
    app.set_drive_sort(clicked.as_str(), next_desc);
}

/// The direction marker, on the active column only.
fn sort_arrow(key: SortKey, active: SortKey, desc: bool) -> &'static str {
    if key == active {
        if desc { "↓" } else { "↑" }
    } else {
        ""
    }
}

/// The breadcrumb trail: every segment is a way back up.
fn breadcrumbs(current: &str, app: &App) -> Element {
    let parts: Vec<&str> = current.split('/').filter(|s| !s.is_empty()).collect();
    let mut acc = String::new();
    let mut crumbs: Vec<(String, String)> = vec![("My drive".to_string(), "/".to_string())];
    for part in &parts {
        acc = format!("{acc}/{part}");
        crumbs.push((part.to_string(), acc.clone()));
    }
    let last = crumbs.len() - 1;
    rsx! {
        for (i, (label, target)) in crumbs.into_iter().enumerate() {
            if i > 0 {
                span { class: "crumb-sep", Icon { name: "chevron-right", size: 13 } }
            }
            {
                let app = app.clone();
                rsx! {
                    button {
                        class: "crumb",
                        class: if i == last { "here" },
                        onclick: move |_| {
                            if i != last {
                                app.navigate_drive(target.clone());
                            }
                        },
                        "{label}"
                    }
                }
            }
        }
    }
}

/// One listing row. Clicking the name selects (ctrl/cmd toggles), double-clicking opens a
/// folder or downloads a file; the checkbox is the explicit multi-select. In search mode a
/// file also offers the way to its containing folder — a result is a place, not just a name.
fn open_preview_modal(
    entry: &Entry,
    preview_url: &str,
    siblings: &[crate::state::PreviewItem],
) -> Modal {
    if let Some(pos) = siblings.iter().position(|it| it.path == entry.path) {
        Modal::Preview {
            items: siblings.to_vec(),
            index: pos,
        }
    } else {
        Modal::Preview {
            items: vec![crate::state::PreviewItem {
                name: entry.name.clone(),
                path: entry.path.clone(),
                size: entry.size,
                mtime: entry.mtime,
                preview_url: preview_url.to_string(),
                is_video: fmt::is_video(&entry.name),
                share_link: None,
            }],
            index: 0,
        }
    }
}

fn row(
    app: &App,
    entry: Entry,
    selected: &[String],
    mut selection: Signal<Vec<String>>,
    search_mode: bool,
    preview_items: &[crate::state::PreviewItem],
) -> Element {
    let is_sel = selected.contains(&entry.path);
    let icon = if entry.is_dir {
        "folder"
    } else {
        match fmt::file_kind(&entry.name) {
            "media" => "film",
            "archive" => "archive",
            _ => "file",
        }
    };
    let icon_class = if entry.is_dir {
        "folder"
    } else {
        fmt::file_kind(&entry.name)
    };
    let size = if entry.is_dir {
        String::new()
    } else {
        fmt::bytes(entry.size)
    };
    let date = entry
        .mtime
        .map(fmt::date)
        .unwrap_or_else(|| "—".to_string());

    let mut app_open = app.clone();
    let entry_open = entry.clone();
    let entry_select = entry.clone();
    let mut app_preview = app.clone();
    let entry_preview = entry.clone();
    let preview_items_open = preview_items.to_vec();
    let preview_items_btn = preview_items.to_vec();
    let mut app_dl = app.clone();
    let entry_dl = entry.clone();
    let mut app_share = app.clone();
    let entry_share = entry.clone();
    let mut app_del = app.clone();
    let entry_del = entry.clone();
    let entry_check = entry.clone();
    let entry_goto = entry.clone();
    let thumb_uri = entry
        .thumb
        .as_ref()
        .and_then(|u| app.thumbs.read().get(u).filter(|s| !s.is_empty()).cloned());
    let has_preview = !entry.is_dir && entry.preview.is_some();

    rsx! {
        div { class: "row", class: if is_sel { "selected" }, key: "{entry.path}",
            span { class: "c-check",
                CheckBox {
                    checked: is_sel,
                    ontoggle: Callback::new(move |_| {
                        let p = entry_check.path.clone();
                        let mut sel = selection.write();
                        if let Some(pos) = sel.iter().position(|s| s == &p) {
                            sel.remove(pos);
                        } else {
                            sel.push(p);
                        }
                    }),
                }
            }
            div {
                class: "c-name",
                onclick: move |evt| {
                    let p = entry_select.path.clone();
                    let mut sel = selection.write();
                    if evt.modifiers().ctrl() || evt.modifiers().meta() {
                        if let Some(pos) = sel.iter().position(|s| s == &p) {
                            sel.remove(pos);
                        } else {
                            sel.push(p);
                        }
                    } else {
                        sel.clear();
                        sel.push(p);
                    }
                },
                ondoubleclick: move |_| {
                    if entry_open.is_dir {
                        app_open.navigate_drive(entry_open.path.clone());
                    } else if let Some(preview_url) = &entry_open.preview {
                        let modal = open_preview_modal(&entry_open, preview_url, &preview_items_open);
                        app_open.modal.set(modal);
                    } else {
                        app_open.modal.set(Modal::Download {
                            title: "Download file".to_string(),
                            source: entry_open.path.clone(),
                            is_dir: false,
                            is_share: false,
                        });
                    }
                },
                if let Some(uri) = thumb_uri {
                    img { class: "fthumb", src: "{uri}", alt: "" }
                } else {
                    span { class: "ficon {icon_class}", Icon { name: icon, size: 16 } }
                }
                span { class: "nm", "{entry.name}" }
            }
            span { class: "c-size", "{size}" }
            span { class: "c-date", "{date}" }
            span { class: "c-actions",
                if search_mode && !entry.is_dir {
                    {
                        let app_goto = app.clone();
                        rsx! {
                            IconBtn {
                                icon: "open-folder",
                                onclick: move |_| {
                                    let parent = fmt::parent(&entry_goto.path);
                                    app_goto.navigate_drive(parent);
                                },
                            }
                        }
                    }
                }
                if has_preview {
                    IconBtn {
                        icon: "eye",
                        onclick: move |_| {
                            if let Some(preview_url) = &entry_preview.preview {
                                let modal = open_preview_modal(
                                    &entry_preview,
                                    preview_url,
                                    &preview_items_btn,
                                );
                                app_preview.modal.set(modal);
                            }
                        },
                    }
                }
                if entry.is_dir {
                    IconBtn {
                        icon: "open-folder",
                        onclick: move |_| app_dl.navigate_drive(entry_dl.path.clone()),
                    }
                } else {
                    IconBtn {
                        icon: "download",
                        onclick: move |_| {
                            app_dl.modal.set(Modal::Download {
                                title: "Download file".to_string(),
                                source: entry_dl.path.clone(),
                                is_dir: false,
                                is_share: false,
                            });
                        },
                    }
                }
                IconBtn {
                    icon: "link",
                    onclick: move |_| app_share.modal.set(Modal::ShareCreate { paths: vec![entry_share.path.clone()] }),
                }
                IconBtn {
                    icon: "trash",
                    danger: true,
                    onclick: move |_| app_del.modal.set(Modal::Delete { paths: vec![entry_del.path.clone()] }),
                }
            }
        }
    }
}

/// One grid tile: thumbnail (or folder/file icon), filename, size, checkbox, and preview trigger.
fn tile(
    app: &App,
    entry: Entry,
    selected: &[String],
    mut selection: Signal<Vec<String>>,
    tile_px: u32,
    tile_h: f64,
    preview_items: &[crate::state::PreviewItem],
) -> Element {
    let is_sel = selected.contains(&entry.path);
    let icon = if entry.is_dir {
        "folder"
    } else {
        match fmt::file_kind(&entry.name) {
            "media" => "film",
            "archive" => "archive",
            _ => "file",
        }
    };
    let icon_class = if entry.is_dir {
        "folder"
    } else {
        fmt::file_kind(&entry.name)
    };
    let size = if entry.is_dir {
        String::new()
    } else {
        fmt::bytes(entry.size)
    };
    let is_video = !entry.is_dir && fmt::is_video(&entry.name);
    let has_preview = !entry.is_dir && entry.preview.is_some();
    let thumb_uri = {
        let map = app.thumbs.read();
        entry
            .preview
            .as_ref()
            .and_then(|u| map.get(u))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                entry
                    .thumb
                    .as_ref()
                    .and_then(|u| map.get(u))
                    .filter(|s| !s.is_empty())
            })
            .cloned()
    };
    let folder_uris: Vec<String> = if entry.is_dir {
        let urls = app.folder_thumbs.read().get(&entry.path).cloned();
        match urls {
            Some(urls) => {
                let map = app.thumbs.read();
                urls.iter()
                    .filter_map(|u| map.get(u).filter(|s| !s.is_empty()).cloned())
                    .take(4)
                    .collect()
            }
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    let thumb_h = (tile_px * 3) / 4;

    let entry_check = entry.clone();
    let entry_select = entry.clone();
    let entry_open = entry.clone();
    let mut app_open = app.clone();
    let entry_preview = entry.clone();
    let preview_items_open = preview_items.to_vec();
    let preview_items_btn = preview_items.to_vec();
    let mut app_preview = app.clone();

    rsx! {
        div {
            class: "tile",
            class: if is_sel { "selected" },
            key: "{entry.path}",
            style: "width: {tile_px}px; height: {tile_h:.0}px",
            onclick: move |evt| {
                let p = entry_select.path.clone();
                let mut sel = selection.write();
                if evt.modifiers().ctrl() || evt.modifiers().meta() {
                    if let Some(pos) = sel.iter().position(|s| s == &p) {
                        sel.remove(pos);
                    } else {
                        sel.push(p);
                    }
                } else {
                    sel.clear();
                    sel.push(p);
                }
            },
            ondoubleclick: move |_| {
                if entry_open.is_dir {
                    app_open.navigate_drive(entry_open.path.clone());
                } else if let Some(preview_url) = &entry_open.preview {
                    let modal = open_preview_modal(&entry_open, preview_url, &preview_items_open);
                    app_open.modal.set(modal);
                } else {
                    app_open.modal.set(Modal::Download {
                        title: "Download file".to_string(),
                        source: entry_open.path.clone(),
                        is_dir: false,
                        is_share: false,
                    });
                }
            },
            div { class: "tile-top",
                CheckBox {
                    checked: is_sel,
                    ontoggle: Callback::new(move |_| {
                        let p = entry_check.path.clone();
                        let mut sel = selection.write();
                        if let Some(pos) = sel.iter().position(|s| s == &p) {
                            sel.remove(pos);
                        } else {
                            sel.push(p);
                        }
                    }),
                }
                if has_preview {
                    IconBtn {
                        icon: "eye",
                        size: 13,
                        onclick: move |_| {
                            if let Some(preview_url) = &entry_preview.preview {
                                let modal = open_preview_modal(
                                    &entry_preview,
                                    preview_url,
                                    &preview_items_btn,
                                );
                                app_preview.modal.set(modal);
                            }
                        },
                    }
                }
            }
            div { class: "tile-thumb", style: "height: {thumb_h}px",
                if entry.is_dir && !folder_uris.is_empty() {
                    if folder_uris.len() == 1 {
                        img { class: "tile-img", src: "{folder_uris[0]}", alt: "" }
                    } else {
                        div { class: "tile-collage",
                            for i in 0..4usize {
                                div { class: "tile-collage-cell", key: "{i}",
                                    if let Some(uri) = folder_uris.get(i) {
                                        img { src: "{uri}", alt: "" }
                                    }
                                }
                            }
                        }
                    }
                } else if let Some(uri) = thumb_uri {
                    img { class: "tile-img", src: "{uri}", alt: "" }
                } else {
                    span {
                        class: "ficon {icon_class}",
                        style: "width: 44px; height: 44px; min-width: 44px; border-radius: 12px",
                        Icon { name: icon, size: 22 }
                    }
                }
            }
            div { class: "tile-meta",
                div { class: "tile-name", "{entry.name}" }
                div { class: "tile-sub",
                    span { "{size}" }
                    if is_video {
                        span { class: "badge sky", "video" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Entry, SortKey, TypeFilter, cache_label, derived_head, derived_head_of, prepare,
        virtual_window,
    };

    /// A cached picture's label must name the age and never the drive's authority: a window that
    /// says "4m old" tells the user something they can act on, and one that says "your files" does
    /// not.
    #[test]
    fn a_cache_label_names_the_age_and_nothing_else() {
        assert_eq!(cache_label(45), "from cache · just now");
        assert_eq!(cache_label(22 * 60), "from cache · 22m ago");
        assert_eq!(cache_label(3 * 86_400), "from cache · 3d ago");
        let text = cache_label(22 * 60);
        assert!(
            !text.contains("drive") && !text.contains("live"),
            "a cache label must not borrow the drive's authority: {text}"
        );
    }

    /// The derivation's coverage is said in the same breath as its rows, and the only completeness
    /// claim it may make is about the folders this install has actually listed.
    #[test]
    fn a_derivation_head_says_how_much_of_the_scope_it_actually_saw() {
        let partial = terabox_core::cache::Derived {
            entries: vec![],
            folders: 12,
            holes: 3,
            age_secs: 120,
            truncated: false,
        };
        let text = derived_head(&partial);
        assert!(text.contains("12 cached folders"), "{text}");
        assert!(
            text.contains("3 folder(s) in this scope were never listed"),
            "{text}"
        );
        assert!(!text.contains("whole drive"), "no drive-wide claim: {text}");

        let complete = terabox_core::cache::Derived {
            holes: 0,
            ..partial.clone()
        };
        let text = derived_head(&complete);
        assert!(
            text.contains("every folder in this scope is listed here"),
            "a scope claim, not a drive claim: {text}"
        );
        assert!(!text.contains("whole drive"), "{text}");

        // The machine-shaped block says the same thing in the same words, so a served-under-refusal
        // answer cannot drift from a pre-walk derivation.
        let block = complete.block();
        assert!(
            derived_head_of(&block).contains("12 cached folders"),
            "{}",
            derived_head_of(&block)
        );
    }

    fn entry(name: &str, is_dir: bool, size: u64, mtime: Option<u64>) -> Entry {
        Entry {
            name: name.to_string(),
            path: format!("/{name}"),
            is_dir,
            size,
            mtime,
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }
    }

    fn names(entries: &[Entry]) -> Vec<&str> {
        entries.iter().map(|e| e.name.as_str()).collect()
    }

    /// Two folders and three files: distinct sizes and mtimes, one file with no mtime,
    /// and a folder whose name differs from a file's only by case and extension.
    fn sample() -> Vec<Entry> {
        vec![
            entry("beta.txt", false, 300, Some(30)),
            entry("Alpha", true, 0, Some(10)),
            entry("alpha.txt", false, 100, Some(20)),
            entry("zeta", true, 0, Some(5)),
            entry("gamma.bin", false, 200, None),
        ]
    }

    #[test]
    fn folders_stay_first_under_every_key_and_direction() {
        for key in [SortKey::Name, SortKey::Size, SortKey::Modified] {
            for desc in [false, true] {
                for natural in [false, true] {
                    let out = prepare(&sample(), key, desc, natural, "", TypeFilter::All);
                    let files_at = out.iter().position(|e| !e.is_dir).unwrap_or(out.len());
                    assert!(out[..files_at].iter().all(|e| e.is_dir));
                    assert!(out[files_at..].iter().all(|e| !e.is_dir));
                }
            }
        }
    }

    #[test]
    fn name_sorts_case_insensitively_both_directions() {
        for natural in [false, true] {
            let asc = prepare(
                &sample(),
                SortKey::Name,
                false,
                natural,
                "",
                TypeFilter::All,
            );
            assert_eq!(
                names(&asc),
                ["Alpha", "zeta", "alpha.txt", "beta.txt", "gamma.bin"]
            );
            let desc = prepare(&sample(), SortKey::Name, true, natural, "", TypeFilter::All);
            assert_eq!(
                names(&desc),
                ["zeta", "Alpha", "gamma.bin", "beta.txt", "alpha.txt"]
            );
        }
    }

    #[test]
    fn natural_and_lexi_name_orders_disagree_on_numbers() {
        let numbered = vec![
            entry("img (10).JPG", false, 10, None),
            entry("img (2).JPG", false, 10, None),
            entry("img (100).JPG", false, 10, None),
            entry("img (1).JPG", false, 10, None),
        ];
        let nat_asc = prepare(&numbered, SortKey::Name, false, true, "", TypeFilter::All);
        assert_eq!(
            names(&nat_asc),
            [
                "img (1).JPG",
                "img (2).JPG",
                "img (10).JPG",
                "img (100).JPG"
            ]
        );
        let nat_desc = prepare(&numbered, SortKey::Name, true, true, "", TypeFilter::All);
        assert_eq!(
            names(&nat_desc),
            [
                "img (100).JPG",
                "img (10).JPG",
                "img (2).JPG",
                "img (1).JPG"
            ]
        );
        let lexi_asc = prepare(&numbered, SortKey::Name, false, false, "", TypeFilter::All);
        assert_eq!(
            names(&lexi_asc),
            [
                "img (1).JPG",
                "img (10).JPG",
                "img (100).JPG",
                "img (2).JPG"
            ]
        );
    }

    #[test]
    fn size_desc_ties_break_by_name_ascending() {
        let out = prepare(&sample(), SortKey::Size, true, true, "", TypeFilter::All);
        // The folders tie at size 0: name ascending even though the key is descending.
        assert_eq!(
            names(&out),
            ["Alpha", "zeta", "beta.txt", "gamma.bin", "alpha.txt"]
        );
    }

    #[test]
    fn an_unknown_mtime_sorts_as_oldest() {
        let asc = prepare(
            &sample(),
            SortKey::Modified,
            false,
            true,
            "",
            TypeFilter::All,
        );
        assert_eq!(
            names(&asc),
            ["zeta", "Alpha", "gamma.bin", "alpha.txt", "beta.txt"]
        );
        let desc = prepare(
            &sample(),
            SortKey::Modified,
            true,
            true,
            "",
            TypeFilter::All,
        );
        assert_eq!(
            names(&desc),
            ["Alpha", "zeta", "beta.txt", "alpha.txt", "gamma.bin"]
        );
    }

    #[test]
    fn the_filter_is_a_case_insensitive_substring_of_the_name() {
        let out = prepare(
            &sample(),
            SortKey::Name,
            false,
            true,
            "ALPHA",
            TypeFilter::All,
        );
        assert_eq!(names(&out), ["Alpha", "alpha.txt"]);
    }

    #[test]
    fn filter_and_sort_combine_with_folders_still_first() {
        let out = prepare(&sample(), SortKey::Size, true, true, "TA", TypeFilter::All);
        assert_eq!(names(&out), ["zeta", "beta.txt"]);
    }

    #[test]
    fn an_empty_or_whitespace_needle_keeps_everything() {
        assert_eq!(
            prepare(&sample(), SortKey::Name, false, true, "", TypeFilter::All).len(),
            5
        );
        assert_eq!(
            prepare(
                &sample(),
                SortKey::Name,
                false,
                true,
                "   ",
                TypeFilter::All
            )
            .len(),
            5
        );
    }

    #[test]
    fn virtual_window_bounds_slice_and_spacers_for_5k_items() {
        let (start, end, top, bot) = virtual_window(5000, 1, 55.0, 0.0, 720.0, 6);
        assert_eq!(start, 0);
        assert!(end < 30, "only viewport + overscan mounted, got {end}");
        assert_eq!(top, 0.0);
        assert!((bot - (5000 - end) as f64 * 55.0).abs() < 0.01);

        let (start, end, top, bot) = virtual_window(5000, 5, 220.0, 11000.0, 720.0, 2);
        assert_eq!(start % 5, 0);
        assert!(start > 200 && end < 320);
        assert!(top > 0.0 && bot > 0.0);
    }

    #[test]
    fn type_filter_partitions_entries_and_detects_media() {
        let items = vec![
            entry("Photos", true, 0, None),
            entry("vacay.JPG", false, 100, None),
            entry("clip.mp4", false, 200, None),
            entry("song.flac", false, 300, None),
            entry("notes.txt", false, 50, None),
            entry("movie.mp4", true, 0, None), // folder named like media stays a folder
        ];
        assert_eq!(
            names(&prepare(
                &items,
                SortKey::Name,
                false,
                true,
                "",
                TypeFilter::Folders
            )),
            ["movie.mp4", "Photos"]
        );
        assert_eq!(
            names(&prepare(
                &items,
                SortKey::Name,
                false,
                true,
                "",
                TypeFilter::Files
            )),
            ["clip.mp4", "notes.txt", "song.flac", "vacay.JPG"]
        );
        assert_eq!(
            names(&prepare(
                &items,
                SortKey::Name,
                false,
                true,
                "",
                TypeFilter::Media
            )),
            ["clip.mp4", "song.flac", "vacay.JPG"]
        );
        assert_eq!(
            names(&prepare(
                &items,
                SortKey::Name,
                false,
                true,
                "clip",
                TypeFilter::Media
            )),
            ["clip.mp4"]
        );
        assert!(
            prepare(
                &items,
                SortKey::Name,
                false,
                true,
                "notes",
                TypeFilter::Media
            )
            .is_empty()
        );
    }
}

//! Moving bytes to disk: the `.part`/`.json` lifecycle, resume, and completion checks.
//!
//! Deliberately ignorant of TeraBox, shares, and folders: it takes a URL that yields file bytes and
//! a target path, which is what lets one engine serve a drive file, a share file, and later an MCP
//! caller.

use std::io::{Read, Seek, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tokio_util::sync::CancellationToken;

use crate::error::{Result, TeraBoxError};
use crate::wire::WireClient;

/// Where a partial's bytes came from — the manifest's memory of the run that wrote them, so a
/// face can offer "resume" without the user remembering what they asked for. A share source is
/// the ORIGINAL link, never a staged copy's drive path: staging is one route's implementation
/// detail, and re-running the link is what re-stages correctly.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SourceSpec {
    pub kind: SourceKind,
    pub path: String,
    pub recursive: bool,
    pub account: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Drive,
    Share,
}

/// How the target got its bytes. A type rather than a string because both faces have to branch on
/// it: `--json` reports which rule fired, and the human line says "already there" instead of
/// pretending it fetched something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Downloaded,
    AlreadyComplete,
}

/// What one finished (or refused) transfer reports.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Outcome {
    pub target: PathBuf,
    pub bytes: u64,
    pub disposition: Disposition,
    /// Bytes that were already on disk when this run continued a `.part`. Zero means a clean fetch.
    pub resumed_from: u64,
    /// The digest of the bytes we wrote, when we hashed them.
    pub md5: Option<String>,
    /// What the drive recorded for the file, so a mismatch is diagnosable from `--json` alone.
    pub md5_expected: Option<String>,
    /// `Some(false)` is a report, not a failure: the recorded digest is not a digest of the served
    /// bytes, so it cannot gate completion. See the note on `pull`.
    pub md5_matched: Option<bool>,
    /// Which form the recorded md5 was recognized as: the content digest, the chunked upload's
    /// block-list record, or neither. A report, never a gate — `None` when nothing was recorded
    /// or nothing was hashed (an untouched file).
    pub md5_provenance: Option<crate::digest::Md5Provenance>,
}

/// Resume state for one target, keyed by its path so two outputs never share a `.part`.
struct Resume {
    part: PathBuf,
    meta: PathBuf,
}

impl Resume {
    fn for_target(state_dir: &Path, target: &Path) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(target.as_os_str().as_encoded_bytes());
        let key: String = hasher
            .finalize()
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let dir = state_dir.join("transfers");
        Self {
            part: dir.join(format!("{key}.part")),
            meta: dir.join(format!("{key}.json")),
        }
    }
}

/// One file to move: where its bytes come from, where they land, and how to report progress.
///
/// A struct rather than nine positional arguments. `force`, an optional digest and a progress sink in
/// a row is exactly how two of them get swapped at a call site, and the compiler cannot catch a
/// `bool`/`bool` transposition.
#[derive(Debug)]
pub struct Item<'a> {
    pub dlink: &'a str,
    pub target: &'a Path,
    pub state_dir: &'a Path,
    pub size: Option<u64>,
    pub md5: Option<&'a str>,
    pub force: bool,
    /// Ask for the file in this many byte spans at once. `0` and `1` both mean one stream: the whole
    /// thing, in order. Splitting only matters when the ceiling is per connection rather than per
    /// file, which is a fact about the server, so it is opt-in until measured.
    pub spans: usize,
    /// Where this file's bytes-to-report go. `None` for a caller that only wants the outcome.
    pub progress: Option<Progress>,
    /// The run's stop signal. Run identity, not request semantics — the same dlink fetched by two
    /// runs differs only in who may stop it — which is why it rides beside the progress sink rather
    /// than inside any request shape. A cancelled pull leaves the `.part` and manifest exactly as a
    /// killed run does: bytes so far, resumable, never a half-written file at the target.
    pub cancel: &'a CancellationToken,
    /// The run's origin, recorded in the manifest so the inventory can offer a one-click resume.
    /// `None` for callers with no run to remember (tests, convenience wrappers).
    pub source: Option<SourceSpec>,
}

/// The fields a spanned pull needs, bundled because the alternative was an eight-argument function.
///
/// `pull` destructures its `Item` at the top, so a plain `&item` cannot reach `pull_spans`; this
/// carries exactly what that path reads and nothing else.
struct Source<'a> {
    dlink: &'a str,
    target: &'a Path,
    size: Option<u64>,
    md5: Option<&'a str>,
}

/// A span of a spanned transfer, and whether it is filled.
///
/// The record is the only proof of completeness for this path: the `.part` is preallocated to the
/// file's full size before a single byte is fetched, so its length matches the source whether it holds
/// the whole file or nothing. A resume that trusted `metadata().len()` would rename a hollow file and
/// call it a download, which is why the span path never consults file length.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Span {
    start: u64,
    end: u64,
    done: bool,
}

impl Span {
    fn len(&self) -> u64 {
        self.end - self.start + 1
    }
}

/// Fetch one file as several byte spans at once, so a per-connection ceiling stops being the ceiling
/// for the file.
///
/// The plan comes from the caller and is stable across runs for a given size and span count, which is
/// what lets a finished span be reused after a kill: the record on disk says which are filled, and a
/// re-run with the same `--ranges` asks for nothing it already has.
#[allow(clippy::too_many_arguments)]
async fn pull_spans(
    wire: &WireClient,
    resume: &Resume,
    src: &Source<'_>,
    plan: &[(u64, u64)],
    force: bool,
    progress: Option<Progress>,
    cancel: &CancellationToken,
    source: Option<&SourceSpec>,
) -> Result<Outcome> {
    let size = src.size.ok_or_else(|| {
        TeraBoxError::Internal("cannot span a file whose size the source did not say".to_string())
    })?;
    let spans: Vec<Span> = if force {
        plan.iter()
            .map(|(start, end)| Span {
                start: *start,
                end: *end,
                done: false,
            })
            .collect()
    } else {
        match read_spans(&resume.meta) {
            // Same plan as a previous run: keep the spans it finished. A different plan (different
            // `--ranges`, or a size that moved) means the offsets do not line up, so nothing already
            // written can be trusted to sit where the new layout expects it.
            Some(previous) if matches_plan(&previous, plan) => previous,
            _ => plan
                .iter()
                .map(|(start, end)| Span {
                    start: *start,
                    end: *end,
                    done: false,
                })
                .collect(),
        }
    };

    let filled: u64 = spans.iter().filter(|s| s.done).map(Span::len).sum();
    if filled == size {
        // Everything arrived and the process died before the rename. Seal it, do not re-fetch.
        return seal(resume, src.target, src.md5, size, size).await;
    }

    // Preallocate so a span can write at its offset without the file having to grow into shape first.
    // Truncate only when `--force` explicitly asked for a fresh pull.
    let prealloc = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(force)
        .open(&resume.part)
        .map_err(|e| storage(&resume.part, e))?;
    prealloc
        .set_len(size)
        .map_err(|e| storage(&resume.part, e))?;
    drop(prealloc);
    write_spans(&resume.meta, src.target, src.size, src.md5, &spans, source)?;

    if let Some(p) = &progress {
        p.emit(crate::progress::Event::Started {
            id: p.id,
            path: src.target.display().to_string(),
            size: Some(size),
            resumed_from: filled,
        });
    }

    let pending: Vec<(usize, Span)> = spans
        .iter()
        .enumerate()
        .filter(|(_, s)| !s.done)
        .map(|(i, s)| (i, s.clone()))
        .collect();
    // Each span records itself the moment it lands, under a lock held only for the mark-and-write
    // (never across an await). Recording inside the span future rather than after `join_all` is what
    // makes a cancel — or a kill — cost only the spans still in flight: a span that finished but was
    // not yet recorded would be paid for twice on the next run.
    let spans = std::sync::Mutex::new(spans);
    let results = tokio::select! {
        results = futures::future::join_all(pending.iter().map(|(index, span)| {
            // Cloned per span rather than moved: the sink is shared by every span of this file, which is
            // what makes one row advance across all of them instead of one row per connection.
            let progress = progress.clone();
            let spans = &spans;
            async move {
                let got =
                    fetch_span(wire, src.dlink, span, &resume.part, progress.as_ref(), cancel).await;
                let recorded = match got {
                    Ok(received) => {
                        let mut spans = spans.lock().expect("spans record");
                        spans[*index].done = true;
                        write_spans(&resume.meta, src.target, src.size, src.md5, &spans, source)
                            .map(|()| received)
                    }
                    Err(e) => Err(e),
                };
                (*index, recorded)
            }
        })) => results,
        // Dropping the join drops every in-flight span request at once; the spans already recorded
        // stay recorded, which is exactly the state a killed run leaves.
        _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
    };
    let spans = spans.into_inner().expect("spans record");
    for (_index, received) in results {
        // The per-span byte count is verified inside `fetch_span` and the landing recorded inside
        // the span future; reaching here means the span is whole.
        received?;
    }

    if !spans.iter().all(|s| s.done) {
        return Err(TeraBoxError::Internal(
            "span fetching ended with spans unfilled".to_string(),
        ));
    }
    seal(resume, src.target, src.md5, size, filled).await
}

/// One span: ask for exactly it, and write it where it belongs.
async fn fetch_span(
    wire: &WireClient,
    dlink: &str,
    span: &Span,
    part: &Path,
    progress: Option<&Progress>,
    cancel: &CancellationToken,
) -> Result<u64> {
    if cancel.is_cancelled() {
        return Err(TeraBoxError::Cancelled);
    }
    let mut response = tokio::select! {
        response = wire.download_span(dlink, span.start, span.end) => response?,
        _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
    };
    if !(200..300).contains(&response.status()) {
        return Err(TeraBoxError::HttpStatus {
            status: response.status(),
            snippet: String::new(),
        });
    }
    // A whole-document answer to a bounded request means the server ignored the range. Writing that
    // body at a mid-file offset would splice the file's beginning into its middle, so this is a hard
    // stop rather than a fallback — and the honest signal for the question "can this server be
    // spanned at all", which is what the measurement is for.
    if !response.is_range() {
        return Err(TeraBoxError::Internal(format!(
            "the server ignored the bounded range {}-{} and sent the whole file; fetch without \
             --ranges",
            span.start, span.end
        )));
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(part)
        .map_err(|e| storage(part, e))?;
    file.seek(std::io::SeekFrom::Start(span.start))
        .map_err(|e| storage(part, e))?;
    let mut received = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        // The select drops the in-flight chunk request the moment the run is cancelled, rather
        // than waiting out the idle watchdog for a body nobody will read.
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk?,
            _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
        };
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk).map_err(|e| storage(part, e))?;
        received += chunk.len() as u64;
        if let Some(p) = progress {
            p.emit(crate::progress::Event::Chunk {
                id: p.id,
                bytes: chunk.len() as u64,
            });
        }
    }
    file.flush().map_err(|e| storage(part, e))?;
    if received != span.len() {
        return Err(TeraBoxError::Internal(format!(
            "span {}-{} stopped at {received} of {} bytes; re-run to resume",
            span.start,
            span.end,
            span.len()
        )));
    }
    Ok(received)
}

fn matches_plan(previous: &[Span], plan: &[(u64, u64)]) -> bool {
    previous.len() == plan.len()
        && previous
            .iter()
            .zip(plan.iter())
            .all(|(span, (start, end))| span.start == *start && span.end == *end)
}

fn read_spans(meta: &Path) -> Option<Vec<Span>> {
    let record = std::fs::read_to_string(meta).ok()?;
    serde_json::from_str::<serde_json::Value>(&record)
        .ok()?
        .get("spans")?
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value::<Span>(item.clone()).ok())
                .collect()
        })
}

fn write_json_atomic(meta: &Path, record: &serde_json::Value) -> Result<()> {
    let temp = meta.with_extension("json.tmp");
    let bytes = serde_json::to_vec(record).expect("serializable");
    std::fs::write(&temp, bytes).map_err(|e| storage(&temp, e))?;
    std::fs::rename(&temp, meta).map_err(|e| storage(meta, e))
}

fn write_spans(
    meta: &Path,
    target: &Path,
    expect_size: Option<u64>,
    expect_md5: Option<&str>,
    spans: &[Span],
    source: Option<&SourceSpec>,
) -> Result<()> {
    let record = serde_json::json!({
        "target": target.display().to_string(),
        "size": expect_size,
        "md5": expect_md5,
        "spans": spans,
        "source": source,
    });
    write_json_atomic(meta, &record)
}

/// A span smaller than this is not worth its own request: the connection setup is the work.
const MIN_SPAN: u64 = 1024 * 1024;

/// Split `size` into at most `want` spans, each at least [`MIN_SPAN`], as inclusive `start..=end`
/// byte pairs. A file that cannot cover `want` spans of that minimum gets fewer rather than a
/// zero-length one, and the spans always tile the file exactly once — the last one ends at `size - 1`
/// rather than overshooting, which is what makes the total check below meaningful.
fn spans(size: u64, want: usize) -> Vec<(u64, u64)> {
    let fits = (size / MIN_SPAN) as usize;
    let count = want.clamp(1, fits.max(1));
    if count == 1 {
        return vec![(0, size.saturating_sub(1))];
    }
    let step = size.div_ceil(count as u64);
    (0..count)
        .map(|i| {
            let start = i as u64 * step;
            (start, (start + step - 1).min(size - 1))
        })
        // A rounded-up step can push a trailing span past the end; an empty span would be asked for
        // as `bytes=100-99` and answered as a whole file.
        .filter(|(start, end)| start <= end)
        .collect()
}

/// The shared sink plus this file's row id, so `transfer` can name the bytes it received without
/// knowing how many files a pull contains or what a row looks like.
///
/// Lives in [`crate::progress`] rather than here because [`crate::upload`] hands the same rows to the
/// same faces: two engines, one rendering, and no second definition to drift.
pub use crate::progress::Progress;

/// Whether an incomplete job in the state dir is a download or an upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    #[default]
    Download,
    Upload,
}

/// One incomplete transfer, as the state dir describes it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Job {
    /// The `sha256(target)[0..12]` the files are named for, which is also how an unclaimed `.part`
    /// gets named when no manifest survives to say what it was for (or `upload:<hash>` for uploads).
    pub key: String,
    #[serde(default)]
    pub direction: Direction,
    pub target: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local: Option<PathBuf>,
    /// Bytes present. A floor, never a guess: see `incomplete`.
    pub bytes_present: u64,
    pub expected: Option<u64>,
    pub spanned: bool,
    /// Seconds since the last byte arrived, when the filesystem will say. `None` means the row cannot
    /// be pruned, because nothing can prove it is old.
    pub age_secs: Option<u64>,
    pub state: State,
    /// The run that wrote this partial, when the manifest remembers one. `None` for manifests
    /// from before sources were recorded — a resume button must never guess at a source.
    pub source: Option<SourceSpec>,
}

/// Whether re-running `get` would use this partial, and if not, why not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// The next run continues from where this one stopped.
    Resumable,
    /// Longer than the source claims the file is, so the pull path discards it and starts over.
    WillRefetch,
    /// Every byte is present; the next run renames it without touching the network.
    ReadyToFinish,
    /// A file already sits at the target, so this partial can never be used again.
    Orphaned,
    /// Bytes with no manifest naming a target.
    Unclaimed,
}

/// Every incomplete transfer in the state dir, oldest last byte first.
///
/// "How much is present" comes from two different places on purpose. A single-stream `.part` grows as
/// bytes arrive, so its length *is* progress. A spanned `.part` was preallocated to the full size
/// before anything was fetched, so its length would report a complete file with nothing in it, and
/// only the finished spans can be vouched for — in-flight spans are not counted anywhere, which is
/// why the number is a floor. Reporting the larger figure would be the same lie the pull path refuses
/// when it declines to seal a spanned part by length.
pub fn incomplete(state_dir: &Path) -> Vec<Job> {
    let dir = state_dir.join("transfers");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("part") {
            continue;
        }
        let Some(key) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        let meta_path = path.with_extension("json");
        let length = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let age_secs = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|when| when.elapsed().ok())
            .map(|since| since.as_secs());
        let record = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());

        let (target, expected, spans) = match &record {
            Some(value) => (
                value
                    .get("target")
                    .and_then(|v| v.as_str())
                    .map(PathBuf::from),
                value.get("size").and_then(|v| v.as_u64()),
                read_spans(&meta_path),
            ),
            None => (None, None, None),
        };
        // Lenient like every other manifest field: an absent or malformed source reads as None,
        // never an error — old manifests stay fully readable.
        let source = record
            .as_ref()
            .and_then(|v| v.get("source"))
            .and_then(|v| serde_json::from_value::<SourceSpec>(v.clone()).ok());

        let spanned = spans.as_deref().is_some_and(|s| !s.is_empty());
        let bytes_present = match &spans {
            // A floor: finished spans only, and never more than the file holds.
            Some(spans) if spanned => spans
                .iter()
                .filter(|s| s.done)
                .map(Span::len)
                .sum::<u64>()
                .min(length),
            _ => length,
        };
        let spans_complete = spans
            .as_ref()
            .is_some_and(|s| !s.is_empty() && s.iter().all(|span| span.done));

        jobs.push(Job {
            state: verdict(&target, length, expected, spanned, spans_complete),
            key,
            direction: Direction::Download,
            target,
            local: None,
            bytes_present,
            expected,
            spanned,
            age_secs,
            source,
        });
    }
    jobs.sort_by_key(|job| job.age_secs.unwrap_or(u64::MAX));
    jobs
}

/// What the next `get` would do with this partial.
///
/// `target_occupied` is checked first because it outranks everything else: once something sits at the
/// destination the pull never reads the partial again, so no amount of progress makes it reusable.
fn verdict(
    target: &Option<PathBuf>,
    length: u64,
    expected: Option<u64>,
    spanned: bool,
    spans_complete: bool,
) -> State {
    let Some(target) = target else {
        return State::Unclaimed;
    };
    if std::fs::metadata(target).is_ok() {
        return State::Orphaned;
    }
    if spanned {
        // Length is the preallocated size here, so only the spans can say anything; a part longer than
        // the file is repaired by the next run's own `set_len`, never discarded.
        return if spans_complete {
            State::ReadyToFinish
        } else {
            State::Resumable
        };
    }
    match expected {
        // The pull path refuses to resume past what the source claims, so this one starts over.
        Some(size) if length > size => State::WillRefetch,
        Some(size) if length == size => State::ReadyToFinish,
        _ => State::Resumable,
    }
}

/// Remove the state of one incomplete transfer. Only ever called for a row `incomplete` named first.
pub fn discard(state_dir: &Path, key: &str) -> std::io::Result<()> {
    if key.is_empty()
        || key == "."
        || key == ".."
        || key.contains('/')
        || key.contains('\\')
        || key.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid transfer key: {key}"),
        ));
    }
    let dir = state_dir.join("transfers");
    for ext in ["part", "json"] {
        if let Err(e) = std::fs::remove_file(dir.join(format!("{key}.{ext}"))) {
            // A missing half of the pair is not a failure: the point is that neither file is left.
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Pull `item.dlink` into `item.target`. A `.part` already on disk is continued with a byte range; an
/// existing target is left alone unless `force`. A file appears at its target path or not at all: a
/// killed run leaves only `.part` bytes in the state dir, never a half-written file where the real one
/// was expected.
///
/// Completeness is measured against the length the *response* declares, never against a stored
/// digest. The reason is a live finding: across six files (one PDF, five JPEGs) the served length
/// equalled the recorded `size` every time and the served bytes were valid and identical across
/// refetches — yet the computed md5 never equalled the recorded one. Two files the drive hashes
/// identically also arrived byte-identically, and `api/list` agrees with `filemetas` on every digest,
/// so the drive is self-consistent about a number that describes something other than the bytes the
/// download endpoint serves: confirmed 2026-11-27, it is the chunked upload's creation record —
/// `md5(JSON.stringify(block_list))` over 4 MiB blocks — which share saves inherit from the sharer.
/// Hashing is therefore *reported* (`md5`, `md5_expected`, `md5_matched`) rather than enforced: gating
/// on it would fail every download as corrupt while nothing had gone wrong. Truncation stays fatal,
/// because the response's own length is a fact about the response.
pub async fn pull(wire: &WireClient, item: Item<'_>) -> Result<Outcome> {
    let Item {
        dlink,
        target,
        state_dir,
        size: expect_size,
        md5: expect_md5,
        force,
        spans: want_spans,
        progress,
        cancel,
        source,
    } = item;
    // Before anything else, local or remote: a run stopped before it started owes no request and
    // leaves no state behind. The same check inside the chunk loop catches a stop mid-body.
    if cancel.is_cancelled() {
        return Err(TeraBoxError::Cancelled);
    }
    let resume = Resume::for_target(state_dir, target);
    let dir = state_dir.join("transfers");
    std::fs::create_dir_all(&dir).map_err(|e| storage(&dir, e))?;

    // Existence, not size: the bytes we would write are the served ones, whose length need not equal
    // the drive's record, so a size comparison here would re-fetch forever and then refuse to
    // overwrite the file it just made. Only a *file* counts as already-there: `metadata` succeeds on a
    // directory too, and its length is meaningless, so a directory on the target path was being
    // reported as a completed 0-byte download (found live, with a folder sitting where an image
    // belonged). A collision is something to name, not something to claim success on.
    if !force {
        match std::fs::metadata(target) {
            Ok(existing) if existing.is_file() => {
                return Ok(Outcome {
                    target: target.to_path_buf(),
                    bytes: existing.len(),
                    disposition: Disposition::AlreadyComplete,
                    resumed_from: 0,
                    md5: None,
                    md5_expected: expect_md5.map(str::to_string),
                    md5_matched: None,
                    md5_provenance: None,
                });
            }
            Ok(_) => {
                return Err(TeraBoxError::Storage(format!(
                    "{} already exists and is not a file: this pull cannot write it",
                    target.display()
                )));
            }
            Err(_) => {}
        }
    }

    // Split when the caller asked and the file is big enough to tile usefully. Dispatched here, before
    // the resume arithmetic below, because a spanned transfer answers for its own completeness: see
    // `pull_spans`.
    let plan = match expect_size {
        Some(size) if want_spans > 1 && size >= MIN_SPAN * 2 => spans(size, want_spans),
        _ => Vec::new(),
    };
    if !plan.is_empty() {
        return pull_spans(
            wire,
            &resume,
            &Source {
                dlink,
                target,
                size: expect_size,
                md5: expect_md5,
            },
            &plan,
            force,
            progress,
            cancel,
            source.as_ref(),
        )
        .await;
    }

    let present = if force {
        0
    } else if let Some(prev_spans) = read_spans(&resume.meta) {
        // A spanned `.part` is preallocated to the full file size; its file length is never proof
        // of completeness. Only seal if every span is recorded done, otherwise discard the hollow
        // preallocation and start single-stream cleanly from byte 0.
        if !prev_spans.is_empty()
            && prev_spans.iter().all(|s| s.done)
            && expect_size.is_some_and(|sz| prev_spans.iter().map(Span::len).sum::<u64>() == sz)
        {
            let total = expect_size.expect("checked above");
            return seal(&resume, target, expect_md5, total, total).await;
        }
        let _ = std::fs::remove_file(&resume.meta);
        0
    } else {
        std::fs::metadata(&resume.part)
            .map(|m| m.len())
            .unwrap_or(0)
    };

    // A part that already holds every byte is finished work, not a partial. Asking for
    // `bytes=<size>-` is a zero-length range, and the live server answers that with `http 400`, so a
    // run killed exactly at the boundary would fail on a file it had already downloaded in full and
    // strand the bytes beside it. No request is made here at all.
    if present > 0 && expect_size == Some(present) {
        return seal(&resume, target, expect_md5, present, present).await;
    }
    // Longer than the source says the file is: the part cannot be trusted and the range would be
    // refused, so start over rather than resume something already wrong.
    let present = if expect_size.is_some_and(|size| present > size) {
        0
    } else {
        present
    };

    let mut response = tokio::select! {
        response = wire.download(dlink, present) => response?,
        _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
    };
    if !(200..300).contains(&response.status()) {
        // A refused or vanished file is reported as itself: a 403 on an expired signature is a
        // different answer from a truncated file, and the user should not have to infer it.
        return Err(TeraBoxError::HttpStatus {
            status: response.status(),
            snippet: String::new(),
        });
    }
    // A whole-document answer to a ranged request means the server ignored `Range`. Appending those
    // bytes onto the partial would produce a file of the right length and wrong contents, so the
    // offset is dropped and this very response is written from the start — no second fetch, and no
    // trust in bytes whose meaning just changed.
    let (offset, resumed_from) = if present > 0 && !response.is_range() {
        (0, 0)
    } else {
        (present, present)
    };

    let declared = response.content_length().map(|length| {
        // A 206 declares the length of the range it carries, so the whole file is that plus what is
        // already on disk; a 200 declares the file.
        if response.is_range() {
            length + offset
        } else {
            length
        }
    });

    // Started fires here rather than at the top of the function because `resumed_from` is not a fact
    // until the response says whether it honoured the range: announcing a 5 MiB head start that the
    // server then refused would put the row at a position its bytes never had.
    if let Some(p) = &progress {
        p.emit(crate::progress::Event::Started {
            id: p.id,
            path: target.display().to_string(),
            size: expect_size,
            resumed_from,
        });
    }

    write_json(
        &resume.meta,
        target,
        offset,
        expect_size,
        expect_md5,
        source.as_ref(),
    )?;
    let mut file = open_part(&resume.part, offset)?;
    let mut written = offset;
    loop {
        // Per-chunk check plus the select below: a stop between chunks costs no future at all, and
        // a stop mid-chunk drops the in-flight request immediately instead of waiting out the idle
        // watchdog. Either way the `.part` keeps exactly the bytes written so far — the manifest
        // was recorded before the fetch began — which is the state a killed run leaves.
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk?,
            _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
        };
        let Some(chunk) = chunk else { break };
        file.write_all(&chunk)
            .map_err(|e| storage(&resume.part, e))?;
        if let Some(p) = &progress {
            p.emit(crate::progress::Event::Chunk {
                id: p.id,
                bytes: chunk.len() as u64,
            });
        }
        written += chunk.len() as u64;
    }
    file.flush().map_err(|e| storage(&resume.part, e))?;
    drop(file);

    // Short of what the response promised: a dropped connection, not a digest quirk. The partial
    // stays, so the next run continues instead of starting over.
    if let Some(total) = declared
        && total != written
    {
        return Err(TeraBoxError::Internal(format!(
            "transfer stopped at {written} of {total} bytes; re-run to resume"
        )));
    }

    seal(&resume, target, expect_md5, written, resumed_from).await
}

/// Turn the bytes in `.part` into the finished file: hash them if the source gave a digest, rename
/// onto the target, forget the resume state.
///
/// Shared by the path that just streamed the body and by a part left already complete, so "what does
/// finished mean" is answered once and a resumed file cannot be judged by different rules than a
/// freshly fetched one.
async fn seal(
    resume: &Resume,
    target: &Path,
    expect_md5: Option<&str>,
    written: u64,
    resumed_from: u64,
) -> Result<Outcome> {
    let part = resume.part.clone();
    let meta = resume.meta.clone();
    let target_buf = target.to_path_buf();
    let want_md5 = expect_md5.map(str::to_string);
    let hashes = tokio::task::spawn_blocking(move || -> Result<Option<(String, String)>> {
        let hashes = want_md5
            .as_deref()
            .map(|_| digest_file(&part))
            .transpose()?;
        finish(&Resume { part, meta }, &target_buf)?;
        Ok(hashes)
    })
    .await
    .map_err(|e| TeraBoxError::Internal(format!("seal task panicked: {e}")))??;
    let (md5, block_list) = match hashes {
        Some((whole, blocks)) => (Some(whole), Some(blocks)),
        None => (None, None),
    };

    let md5_matched = match (expect_md5, md5.as_deref()) {
        (Some(wanted), Some(got)) => Some(wanted.eq_ignore_ascii_case(got)),
        _ => None,
    };
    let md5_provenance = crate::digest::classify(expect_md5, md5.as_deref(), block_list.as_deref());

    Ok(Outcome {
        target: target.to_path_buf(),
        bytes: written,
        disposition: Disposition::Downloaded,
        resumed_from,
        md5,
        md5_expected: expect_md5.map(str::to_string),
        md5_matched,
        md5_provenance,
    })
}

fn storage(path: &Path, error: std::io::Error) -> TeraBoxError {
    TeraBoxError::Storage(format!("{}: {error}", path.display()))
}

/// Open the partial for appending at `offset`, or truncate it when starting over. `append` means
/// every write lands at the end without a seek per chunk.
fn open_part(part: &Path, offset: u64) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(true).write(true);
    if offset == 0 {
        options.truncate(true);
    } else {
        options.append(true);
    }
    options.open(part).map_err(|e| storage(part, e))
}

/// The recorded state of an interrupted transfer: what it is for and what the source claimed.
///
/// `started_from` is the offset this run began at, not a live progress reading — the field is written
/// once, before any byte moves, and a killed run's real length is whatever `.part` ended up holding.
/// Progress is recorded per completed range when `transfers list` lands; naming it honestly now keeps
/// a stale file from asserting something false about a partial nobody has checked since.
fn write_json(
    meta: &Path,
    target: &Path,
    offset: u64,
    expect_size: Option<u64>,
    expect_md5: Option<&str>,
    source: Option<&SourceSpec>,
) -> Result<()> {
    let record = serde_json::json!({
        "target": target.display().to_string(),
        "started_from": offset,
        "size": expect_size,
        "md5": expect_md5,
        "source": source,
    });
    write_json_atomic(meta, &record)
}

/// Streamed, not read whole: the RSS bound is a stated requirement, so a checksum pass over a
/// multi-gigabyte file must not hold it in memory. `md5::Digest` is imported inside the function
/// because `sha2` and `md-5` re-export different `digest` crate versions, and a module-level `Digest`
/// would put both in scope for every method call in the file.
///
/// Returns the content digest **and** the chunked creation record's predicted value —
/// `md5(JSON.stringify(block_list))` over [`crate::upload::BASE_BLOCK`] blocks of the same bytes —
/// from the one pass, so naming the recorded md5's form costs no second read. The block rules
/// mirror `upload::scan`: a trailing partial block is a block of its own, and an empty file is one
/// block of no bytes. The derivation assumes the uploader used the 4 MiB base block; a record made
/// with another block size classifies as `Unknown`, never as a guess.
fn digest_file(path: &Path) -> Result<(String, String)> {
    use md5::Digest;
    let block = crate::upload::BASE_BLOCK;
    let mut file = std::fs::File::open(path).map_err(|e| storage(path, e))?;
    let mut whole = md5::Md5::new();
    let mut current = md5::Md5::new();
    let mut blocks = crate::digest::BlockListDigest::new();
    let mut filled = 0u64;
    let mut pushed_any = false;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| storage(path, e))?;
        if read == 0 {
            break;
        }
        let mut taken = 0usize;
        while taken < read {
            let room = (block - filled) as usize;
            let want = room.min(read - taken);
            current.update(&buffer[taken..taken + want]);
            whole.update(&buffer[taken..taken + want]);
            taken += want;
            filled += want as u64;
            if filled == block {
                let hex: String = current
                    .finalize_reset()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect();
                blocks.push(&hex);
                pushed_any = true;
                filled = 0;
            }
        }
    }
    if filled > 0 || !pushed_any {
        let hex: String = current
            .finalize_reset()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        blocks.push(&hex);
    }
    let whole: String = whole
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok((whole, blocks.finish()))
}

/// Move the finished bytes onto the target and forget the resume state. `rename` is what makes
/// completion atomic — a reader sees either nothing or the whole file — and between different
/// filesystems a rename is not possible, which is the normal case for `--to /mnt/…`, so a
/// copy-and-remove fallback keeps the target path the only place a completed file ever appears.
fn finish(resume: &Resume, target: &Path) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| storage(parent, e))?;
    }
    match std::fs::rename(&resume.part, target) {
        Ok(()) => {}
        Err(rename_error) => {
            let file_name = target
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_else(|| "download".into());
            let temp =
                target.with_file_name(format!(".{file_name}.terabox.part.{}", std::process::id()));
            if let Err(e) = std::fs::copy(&resume.part, &temp) {
                let _ = std::fs::remove_file(&temp);
                return Err(TeraBoxError::Storage(format!(
                    "{}: rename failed ({rename_error}), copy failed: {e}",
                    target.display()
                )));
            }
            if let Err(e) = std::fs::rename(&temp, target) {
                let _ = std::fs::remove_file(&temp);
                return Err(TeraBoxError::Storage(format!(
                    "{}: rename failed ({rename_error}), temp rename failed: {e}",
                    target.display()
                )));
            }
            let _ = std::fs::remove_file(&resume.part);
        }
    }
    let _ = std::fs::remove_file(&resume.meta);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Disposition, Item, MIN_SPAN, Outcome, Resume, pull, spans};
    use crate::error::TeraBoxError;
    use crate::wire::WireClient;
    use std::path::Path;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn a_file_too_small_to_tile_falls_back_to_one_span() {
        assert_eq!(super::spans(MIN_SPAN * 2, 8).len(), 2);
        assert_eq!(super::spans(MIN_SPAN * 3 + 5, 8).len(), 3);
        assert_eq!(super::spans(MIN_SPAN - 1, 4), vec![(0, MIN_SPAN - 2)]);
    }

    /// A span plan must tile the file exactly. A gap is a hole nobody ever asked the server for and
    /// nothing detects later; an overlap is two connections writing the same bytes, which the length
    /// check would also not catch. Both are silent, so the tiling is checked directly.
    #[test]
    fn a_span_plan_tiles_the_file_exactly() {
        const M: u64 = MIN_SPAN;
        for (size, want) in [
            (40 * M, 4usize),
            (2 * M + 7, 4),
            (3 * M, 9),
            (M, 4),
            (2 * M - 1, 8),
            (106_117_121, 4),
        ] {
            let plan = spans(size, want);
            assert!(!plan.is_empty(), "nothing planned for {size}/{want}");
            assert!(
                plan.len() <= want.max(1),
                "{size}/{want} made {}",
                plan.len()
            );
            assert_eq!(plan.first().expect("first span").0, 0);
            assert_eq!(
                plan.last().expect("last span").1,
                size - 1,
                "{size}/{want} does not reach the last byte"
            );
            let covered: u64 = plan.iter().map(|(start, end)| end - start + 1).sum();
            assert_eq!(covered, size, "{size}/{want} covered {covered}");
            for pair in plan.windows(2) {
                assert_eq!(pair[0].1 + 1, pair[1].0, "gap or overlap in {plan:?}");
            }
        }
    }

    // Two targets in the same folder with the same filename must not collide on one `.part`, which
    // is what a path-derived key buys over keying on the name.
    #[test]
    fn resume_state_is_keyed_by_the_target_path() {
        let state = Path::new("/state");
        let a = Resume::for_target(state, Path::new("/home/me/report.pdf"));
        let b = Resume::for_target(state, Path::new("/mnt/nas/report.pdf"));
        assert_ne!(a.part, b.part, "same name, different target: two states");
        assert_eq!(a.part.parent(), Some(Path::new("/state/transfers")));
        let key = a
            .part
            .file_stem()
            .expect("file stem")
            .to_string_lossy()
            .into_owned();
        assert_eq!(key.chars().count(), 12, "six bytes as hex: {key}");
        assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
    }

    // Known-answer check on the digest the completion test relies on: if this is wrong, every
    // download reports a mismatch, and that looks exactly like a server problem.
    #[test]
    fn the_digest_is_md5_and_not_something_merely_hex_shaped() {
        let path = std::env::temp_dir().join(format!("terabox-md5-{}", std::process::id()));
        std::fs::write(&path, b"abc").expect("write");
        assert_eq!(
            super::digest_file(&path).expect("digest").0,
            "900150983cd24fb0d6963f7d28e17f72"
        );
        std::fs::write(&path, b"").expect("write");
        assert_eq!(
            super::digest_file(&path).expect("digest").0,
            "d41d8cd98f00b204e9800998ecf8427e"
        );
        // The empty file's creation record: one block of no bytes, framed as the commit sends it.
        assert_eq!(
            super::digest_file(&path).expect("digest").1,
            crate::digest::block_list_digest(&["d41d8cd98f00b204e9800998ecf8427e"])
        );
        let _ = std::fs::remove_file(&path);
    }

    fn md5_hex(bytes: &[u8]) -> String {
        use md5::Digest;
        let mut hasher = md5::Md5::new();
        hasher.update(bytes);
        hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    /// Seal a complete `.part` through `pull`'s no-request shortcut, so the provenance rules are
    /// tested against the same path a live download takes. The unusable dlink is the assertion
    /// that no request was made.
    async fn sealed_part(
        name: &str,
        bytes: &[u8],
        recorded: Option<&str>,
    ) -> (Outcome, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("terabox-prov-{name}-{}", std::process::id()));
        let state = dir.join("state");
        let target = dir.join("out.bin");
        std::fs::create_dir_all(target.parent().unwrap()).expect("create dirs");
        let resume = Resume::for_target(&state, &target);
        std::fs::create_dir_all(resume.part.parent().unwrap()).expect("create state dir");
        std::fs::write(&resume.part, bytes).expect("write the complete part");
        let wire = WireClient::new(Default::default(), None)
            .await
            .expect("build wire client");
        let cancel = CancellationToken::new();
        let outcome = pull(
            &wire,
            Item {
                dlink: "https://invalid.example/file",
                target: &target,
                state_dir: &state,
                size: Some(bytes.len() as u64),
                md5: recorded,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect("a complete part must seal, not fetch");
        (outcome, dir)
    }

    #[tokio::test]
    async fn a_matching_record_is_the_content_form() {
        let recorded = md5_hex(b"12345");
        let (outcome, dir) = sealed_part("content", b"12345", Some(&recorded)).await;
        assert_eq!(outcome.md5_matched, Some(true));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::Content)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The live finding as a regression: a multi-block file whose recorded md5 is the block-list
    /// digest of the served bytes is a complete download with a named creation record, not an
    /// unexplained mismatch.
    #[tokio::test]
    async fn a_chunked_creation_record_is_named_not_shrugged_at() {
        let block = crate::upload::BASE_BLOCK as usize;
        let bytes = vec![0xABu8; block + 7];
        let blocks = [md5_hex(&bytes[..block]), md5_hex(&bytes[block..])];
        let recorded = crate::digest::block_list_digest(&[blocks[0].as_str(), blocks[1].as_str()]);
        let (outcome, dir) = sealed_part("blocklist", &bytes, Some(&recorded)).await;
        assert_eq!(outcome.md5_matched, Some(false));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::BlockList)
        );
        assert_eq!(outcome.md5.as_deref(), Some(md5_hex(&bytes).as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unrecognized_record_is_unknown_not_a_guess() {
        // Verbatim from a live commit echo: 32 characters, and an `s` among them.
        let (outcome, dir) = sealed_part(
            "unknown",
            b"12345",
            Some("0a555ebe7s233e894f094690a7467aab"),
        )
        .await;
        assert_eq!(outcome.md5_matched, Some(false));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::Unknown)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nothing_recorded_leaves_no_provenance() {
        let (outcome, dir) = sealed_part("silent", b"12345", None).await;
        assert_eq!(outcome.md5, None);
        assert_eq!(outcome.md5_matched, None);
        assert_eq!(outcome.md5_provenance, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A directory sitting on the target path was reported as a finished 0-byte download, because
    /// `metadata()` succeeds for it and its length is not a file size. This is the regression: the
    /// collision must be named, and naming it must not need a server (the check runs before any
    /// request, so the deliberately unusable dlink below is never touched).
    #[tokio::test]
    async fn a_directory_on_the_target_is_a_collision_not_a_finished_download() {
        let dir = std::env::temp_dir().join(format!("terabox-collide-{}", std::process::id()));
        let blocked = dir.join("photo.jpg");
        std::fs::create_dir_all(&blocked).expect("create the colliding directory");
        let wire = WireClient::new(Default::default(), None)
            .await
            .expect("build wire client");
        let cancel = CancellationToken::new();

        let error = pull(
            &wire,
            Item {
                dlink: "https://invalid.example/file",
                target: &blocked,
                state_dir: &dir.join("state"),
                size: Some(1234),
                md5: None,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect_err("a directory is not the file this pull was asked for");

        assert!(matches!(error, TeraBoxError::Storage(_)), "got {error:?}");
        assert!(error.to_string().contains("not a file"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A run killed exactly when the last byte landed leaves a complete `.part` and no target. The
    /// resumable state is already the whole file, so it must be sealed without a request: the same
    /// situation asked for `bytes=<size>-` on the live server and got `http 400`.
    #[tokio::test]
    async fn a_part_holding_every_byte_is_sealed_instead_of_ranged() {
        let dir = std::env::temp_dir().join(format!("terabox-boundary-{}", std::process::id()));
        let state = dir.join("state");
        let target = dir.join("out.bin");
        std::fs::create_dir_all(target.parent().unwrap()).expect("create dirs");
        let resume = Resume::for_target(&state, &target);
        std::fs::create_dir_all(resume.part.parent().unwrap()).expect("create state dir");
        std::fs::write(&resume.part, b"12345").expect("write the complete part");
        let wire = WireClient::new(Default::default(), None)
            .await
            .expect("build wire client");

        // An unusable dlink is the assertion: were any request attempted, this would fail.
        let cancel = CancellationToken::new();
        let outcome = pull(
            &wire,
            Item {
                dlink: "https://invalid.example/file",
                target: &target,
                state_dir: &state,
                size: Some(5),
                md5: None,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect("a complete part must seal, not fetch");

        assert_eq!(outcome.bytes, 5);
        assert_eq!(outcome.resumed_from, 5);
        assert_eq!(std::fs::read(&target).expect("read target"), b"12345");
        assert!(!resume.part.exists(), "resume state must be forgotten");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The other side of the same line: an empty file on the drive is a real, complete download, and
    /// a re-run must still skip it rather than re-fetch nothing.
    #[tokio::test]
    async fn a_zero_byte_file_counts_as_already_complete() {
        let dir = std::env::temp_dir().join(format!("terabox-empty-{}", std::process::id()));
        let target = dir.join("empty.txt");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        std::fs::write(&target, b"").expect("write the empty file");
        let wire = WireClient::new(Default::default(), None)
            .await
            .expect("build wire client");

        let cancel = CancellationToken::new();
        let outcome = pull(
            &wire,
            Item {
                dlink: "https://invalid.example/file",
                target: &target,
                state_dir: &dir.join("state"),
                size: Some(0),
                md5: None,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect("skip without touching the network");

        assert_eq!(outcome.disposition, Disposition::AlreadyComplete);
        assert_eq!(outcome.bytes, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // The state words are the product: `transfers list` exists so a stuck download can be diagnosed
    // without re-running it, and each verdict is a promise about what re-running would do.
    #[test]
    fn a_partial_without_a_manifest_is_unclaimed() {
        let dir = fresh_state_dir("unclaimed");
        std::fs::write(dir.join("transfers/deadbeef0001.part"), b"bytes").unwrap();
        let jobs = super::incomplete(&dir);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, super::State::Unclaimed);
        assert_eq!(jobs[0].key, "deadbeef0001");
        assert!(jobs[0].target.is_none());
    }

    #[test]
    fn verdicts_read_the_length_against_the_declared_size() {
        let dir = fresh_state_dir("verdicts");
        let target = dir.join("out");
        write_manifest(&dir, "aa01", &target.join("a"), Some(100), 50); // resumable
        write_manifest(&dir, "aa02", &target.join("b"), Some(100), 100); // ready to finish
        write_manifest(&dir, "aa03", &target.join("c"), Some(100), 150); // longer than the file
        let jobs = super::incomplete(&dir);
        let state_of = |key: &str| {
            jobs.iter()
                .find(|j| j.key == key)
                .unwrap_or_else(|| panic!("missing {key}"))
                .state
        };
        assert_eq!(state_of("aa01"), super::State::Resumable);
        assert_eq!(state_of("aa02"), super::State::ReadyToFinish);
        assert_eq!(state_of("aa03"), super::State::WillRefetch);
    }

    // The lie this prevents: a spanned `.part` is preallocated to the full size, so its length always
    // equals the expected size and a length-based readout would show an untouched file as complete.
    #[test]
    fn a_spanned_partial_reports_finished_spans_not_preallocated_length() {
        let dir = fresh_state_dir("spanned");
        let target = dir.join("out/big.zip");
        // Preallocated to 300 bytes, but only the first span ever finished.
        std::fs::write(dir.join("transfers/bb01.part"), vec![0u8; 300]).unwrap();
        std::fs::write(
            dir.join("transfers/bb01.json"),
            format!(
                r#"{{"target":"{}","size":300,"spans":[
                    {{"start":0,"end":99,"done":true}},
                    {{"start":100,"end":199,"done":false}},
                    {{"start":200,"end":299,"done":false}}]}}"#,
                target.display()
            ),
        )
        .unwrap();

        let jobs = super::incomplete(&dir);
        assert_eq!(jobs[0].state, super::State::Resumable);
        assert_eq!(jobs[0].bytes_present, 100, "floor: finished spans only");
        assert!(jobs[0].spanned);

        // Mark every span done and the verdict flips: the next `get` only has to rename.
        let manifest = std::fs::read_to_string(dir.join("transfers/bb01.json")).unwrap();
        std::fs::write(
            dir.join("transfers/bb01.json"),
            manifest.replace("\"done\":false", "\"done\":true"),
        )
        .unwrap();
        let jobs = super::incomplete(&dir);
        assert_eq!(jobs[0].state, super::State::ReadyToFinish);
        assert_eq!(jobs[0].bytes_present, 300);
    }

    #[test]
    fn a_partial_whose_target_exists_is_orphaned_however_full_it_is() {
        let dir = fresh_state_dir("orphaned");
        let target = dir.join("out/done.jpg");
        write_manifest(&dir, "cc01", &target, Some(10), 10);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, vec![0u8; 10]).unwrap();
        let jobs = super::incomplete(&dir);
        assert_eq!(jobs[0].state, super::State::Orphaned);
    }

    #[test]
    fn discard_removes_both_halves_and_tolerates_a_missing_one() {
        let dir = fresh_state_dir("discard");
        write_manifest(&dir, "dd01", &dir.join("out/x"), Some(10), 4);
        super::discard(&dir, "dd01").unwrap();
        assert!(!dir.join("transfers/dd01.part").exists());
        assert!(!dir.join("transfers/dd01.json").exists());
        // Idempotent: a key with nothing on disk is not an error, because the point is that neither
        // file is left, not that both were there.
        super::discard(&dir, "dd01").unwrap();
        super::discard(&dir, "never-existed").unwrap();
        assert!(super::incomplete(&dir).is_empty());
    }

    /// A run stopped before it started owes nothing: no request, no `.part`, no manifest. The mock
    /// server holds no routes at all, so any request would be a 404 the pull would report as
    /// something other than `Cancelled` — and the request log proves none went out.
    #[tokio::test]
    async fn a_pre_cancelled_pull_asks_for_nothing() {
        let server = wiremock::MockServer::start().await;
        let dir = fresh_state_dir("pre-cancelled");
        let state = dir.join("state");
        let target = dir.join("out.bin");
        let wire = WireClient::new(
            crate::wire::endpoints::Endpoints {
                host: url::Url::parse(&server.uri()).expect("mock url"),
            },
            None,
        )
        .await
        .expect("wire");
        let cancel = CancellationToken::new();
        cancel.cancel();

        let error = pull(
            &wire,
            Item {
                dlink: &format!("{}/dl/f", server.uri()),
                target: &target,
                state_dir: &state,
                size: Some(10),
                md5: None,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect_err("a cancelled run is not a fetch");
        assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");
        assert!(
            server
                .received_requests()
                .await
                .expect("requests")
                .is_empty(),
            "a pre-cancelled pull must not touch the wire"
        );
        assert!(!state.exists(), "nor leave any state behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cancel after the first chunk: the `.part` keeps exactly the bytes that landed, the manifest
    /// written before the fetch still names the target, and the inventory reads the pair as
    /// `Resumable` — the same state a killed run leaves, which is the whole promise of cooperative
    /// cancellation. The reporter is the trigger because it fires on the chunk itself: no sleep,
    /// no race with the body.
    #[tokio::test]
    async fn a_cancel_after_the_first_chunk_keeps_the_part_resumable() {
        let server = wiremock::MockServer::start().await;
        let size = 4 * MIN_SPAN;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/dl/f"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_bytes(vec![7u8; size as usize]),
            )
            .mount(&server)
            .await;
        let dir = fresh_state_dir("cancel-chunk");
        let state = dir.join("state");
        let target = dir.join("out.bin");
        let wire = WireClient::new(
            crate::wire::endpoints::Endpoints {
                host: url::Url::parse(&server.uri()).expect("mock url"),
            },
            None,
        )
        .await
        .expect("wire");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let reporter: crate::progress::Reporter = std::sync::Arc::new(move |event| {
            if matches!(event, crate::progress::Event::Chunk { .. }) {
                stop.cancel();
            }
        });

        let error = pull(
            &wire,
            Item {
                dlink: &format!("{}/dl/f", server.uri()),
                target: &target,
                state_dir: &state,
                size: Some(size),
                md5: None,
                force: false,
                spans: 1,
                progress: Some(crate::progress::Progress {
                    report: reporter,
                    id: 1,
                }),
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect_err("the run was cancelled mid-body");
        assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");

        let resume = Resume::for_target(&state, &target);
        let landed = std::fs::metadata(&resume.part).expect("part kept").len();
        assert!(landed > 0, "the first chunk was written before the stop");
        assert!(
            landed < size,
            "the stop cost the rest of the body: {landed}"
        );
        assert!(resume.meta.exists(), "the manifest survives the cancel");
        assert!(!target.exists(), "a cancelled pull never seals a file");
        let jobs = super::incomplete(&state);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, super::State::Resumable);
        assert_eq!(jobs[0].bytes_present, landed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The spanned variant of the same promise: a cancel costs only the spans still in flight. The
    /// second span's answer is held back so the first one lands and records itself; the watcher
    /// cancels the moment the manifest proves that landing, which is what makes "only landed spans
    /// are done" a checked fact rather than a timing hope.
    #[tokio::test]
    async fn a_cancelled_spanned_pull_keeps_only_the_landed_spans() {
        let server = wiremock::MockServer::start().await;
        let size = 2 * MIN_SPAN;
        let body: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        #[derive(Clone)]
        struct TwoSpans(Vec<u8>);
        impl wiremock::Respond for TwoSpans {
            fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
                let range = request
                    .headers
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let half = self.0.len() / 2;
                if range.contains("bytes=0-") {
                    wiremock::ResponseTemplate::new(206).set_body_bytes(self.0[..half].to_vec())
                } else {
                    // Held back so the first span is provably landed while this one is in flight.
                    wiremock::ResponseTemplate::new(206)
                        .set_body_bytes(self.0[half..].to_vec())
                        .set_delay(std::time::Duration::from_millis(800))
                }
            }
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/dl/f"))
            .respond_with(TwoSpans(body))
            .mount(&server)
            .await;
        let dir = fresh_state_dir("cancel-spans");
        let state = dir.join("state");
        let target = dir.join("out.bin");
        let wire = WireClient::new(
            crate::wire::endpoints::Endpoints {
                host: url::Url::parse(&server.uri()).expect("mock url"),
            },
            None,
        )
        .await
        .expect("wire");
        let cancel = CancellationToken::new();
        let meta = Resume::for_target(&state, &target).meta;
        let stop = cancel.clone();
        // The watcher polls its own clone: the assertions below read the manifest after the
        // watcher is awaited, and a moved `meta` would not be there to read.
        let polled = meta.clone();
        let watcher = tokio::spawn(async move {
            for _ in 0..500 {
                let landed = std::fs::read_to_string(&polled)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                    .and_then(|v| v.get("spans")?.as_array().cloned())
                    .is_some_and(|spans| {
                        spans
                            .first()
                            .is_some_and(|s| s.get("done").and_then(|d| d.as_bool()) == Some(true))
                    });
                if landed {
                    stop.cancel();
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        });

        let error = pull(
            &wire,
            Item {
                dlink: &format!("{}/dl/f", server.uri()),
                target: &target,
                state_dir: &state,
                size: Some(size),
                md5: None,
                force: false,
                spans: 2,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect_err("the run was cancelled with a span in flight");
        assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");
        watcher.await.expect("watcher");

        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&meta).expect("manifest kept"))
                .expect("json");
        let spans = record["spans"].as_array().expect("spans");
        assert_eq!(
            spans[0]["done"],
            serde_json::json!(true),
            "landed span kept"
        );
        assert_eq!(
            spans[1]["done"],
            serde_json::json!(false),
            "in-flight span not claimed"
        );
        assert!(!target.exists(), "a cancelled pull never seals a file");
        let jobs = super::incomplete(&state);
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].state, super::State::Resumable);
        assert!(jobs[0].spanned);
        assert_eq!(
            jobs[0].bytes_present, MIN_SPAN,
            "the floor is the landed span, not the preallocated length"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A state dir under the per-test sandbox, with `transfers/` inside it.
    fn fresh_state_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("terabox-transfers-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("transfers")).unwrap();
        dir
    }

    /// The manifest remembers the run that wrote it: a source round-trips through both formats,
    /// and a manifest from before sources existed reads as `None` — never a guess.
    #[test]
    fn a_manifest_source_round_trips_and_old_manifests_have_none() {
        let dir = fresh_state_dir("manifest-source");
        let target = dir.join("out.bin");
        let source = super::SourceSpec {
            kind: super::SourceKind::Share,
            path: "https://1024terabox.com/s/1AbCdEf".to_string(),
            recursive: true,
            account: "me@example.com".to_string(),
        };
        // Single-stream format.
        std::fs::write(dir.join("transfers/aa01.part"), vec![0u8; 50]).unwrap();
        super::write_json(
            &dir.join("transfers/aa01.json"),
            &target,
            0,
            Some(100),
            None,
            Some(&source),
        )
        .unwrap();
        // Spanned format.
        std::fs::write(dir.join("transfers/aa02.part"), vec![0u8; 100]).unwrap();
        super::write_spans(
            &dir.join("transfers/aa02.json"),
            &target,
            Some(100),
            None,
            &[super::Span {
                start: 0,
                end: 99,
                done: true,
            }],
            Some(&source),
        )
        .unwrap();
        // An old manifest: no source field at all.
        write_manifest(&dir, "aa03", &target, Some(100), 50);

        let jobs = super::incomplete(&dir);
        assert_eq!(jobs.len(), 3);
        for job in jobs.iter().filter(|j| j.key != "aa03") {
            assert_eq!(job.source.as_ref(), Some(&source), "{}", job.key);
        }
        let old = jobs.iter().find(|j| j.key == "aa03").unwrap();
        assert_eq!(old.source, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A single-stream manifest: `.part` of `length` bytes, declaring `size`, naming `target`.
    fn write_manifest(dir: &Path, key: &str, target: &Path, size: Option<u64>, length: usize) {
        std::fs::write(dir.join(format!("transfers/{key}.part")), vec![0u8; length]).unwrap();
        let size = size.map(|s| s.to_string()).unwrap_or_else(|| "null".into());
        std::fs::write(
            dir.join(format!("transfers/{key}.json")),
            format!(r#"{{"target":"{}","size":{size}}}"#, target.display()),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn spanned_partial_resumed_as_single_stream_is_never_sealed_hollow() {
        let server = wiremock::MockServer::start().await;
        let size = 2 * MIN_SPAN;
        let body: Vec<u8> = (0..size).map(|i| ((i % 251) + 1) as u8).collect();
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/dl/f"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(body.clone()))
            .mount(&server)
            .await;

        let dir = fresh_state_dir("spanned-to-single");
        let state = dir.join("state");
        let target = dir.join("out.bin");
        let resume = Resume::for_target(&state, &target);
        std::fs::create_dir_all(resume.part.parent().unwrap()).unwrap();
        // Simulate an interrupted spanned run: `.part` is preallocated to full `size` (all zeros)
        // while span 1 is still incomplete.
        std::fs::write(&resume.part, vec![0u8; size as usize]).unwrap();
        super::write_spans(
            &resume.meta,
            &target,
            Some(size),
            None,
            &[
                super::Span {
                    start: 0,
                    end: MIN_SPAN - 1,
                    done: true,
                },
                super::Span {
                    start: MIN_SPAN,
                    end: size - 1,
                    done: false,
                },
            ],
            None,
        )
        .unwrap();

        let wire = WireClient::new(
            crate::wire::endpoints::Endpoints {
                host: url::Url::parse(&server.uri()).unwrap(),
            },
            None,
        )
        .await
        .unwrap();
        let cancel = CancellationToken::new();
        let outcome = pull(
            &wire,
            Item {
                dlink: &format!("{}/dl/f", server.uri()),
                target: &target,
                state_dir: &state,
                size: Some(size),
                md5: None,
                force: false,
                spans: 1,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect("single-stream pull should re-fetch instead of sealing hollow");

        assert_eq!(outcome.bytes, size);
        assert_eq!(std::fs::read(&target).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn force_resets_spanned_partial() {
        let server = wiremock::MockServer::start().await;
        let size = 2 * MIN_SPAN;
        let fresh: Vec<u8> = vec![42u8; size as usize];
        #[derive(Clone)]
        struct Ranged(Vec<u8>);
        impl wiremock::Respond for Ranged {
            fn respond(&self, request: &wiremock::Request) -> wiremock::ResponseTemplate {
                let range = request
                    .headers
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if range.contains("bytes=0-") {
                    wiremock::ResponseTemplate::new(206)
                        .set_body_bytes(self.0[..MIN_SPAN as usize].to_vec())
                } else {
                    wiremock::ResponseTemplate::new(206)
                        .set_body_bytes(self.0[MIN_SPAN as usize..].to_vec())
                }
            }
        }
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/dl/f"))
            .respond_with(Ranged(fresh.clone()))
            .mount(&server)
            .await;

        let dir = fresh_state_dir("force-spans");
        let state = dir.join("state");
        let target = dir.join("out.bin");
        let resume = Resume::for_target(&state, &target);
        std::fs::create_dir_all(resume.part.parent().unwrap()).unwrap();
        // Old stale `.part` marked ALL spans done with stale zero bytes.
        std::fs::write(&resume.part, vec![0u8; size as usize]).unwrap();
        super::write_spans(
            &resume.meta,
            &target,
            Some(size),
            None,
            &[
                super::Span {
                    start: 0,
                    end: MIN_SPAN - 1,
                    done: true,
                },
                super::Span {
                    start: MIN_SPAN,
                    end: size - 1,
                    done: true,
                },
            ],
            None,
        )
        .unwrap();

        let wire = WireClient::new(
            crate::wire::endpoints::Endpoints {
                host: url::Url::parse(&server.uri()).unwrap(),
            },
            None,
        )
        .await
        .unwrap();
        let cancel = CancellationToken::new();
        let outcome = pull(
            &wire,
            Item {
                dlink: &format!("{}/dl/f", server.uri()),
                target: &target,
                state_dir: &state,
                size: Some(size),
                md5: None,
                force: true,
                spans: 2,
                progress: None,
                cancel: &cancel,
                source: None,
            },
        )
        .await
        .expect("force pull should overwrite stale completed spans");

        assert_eq!(outcome.resumed_from, 0);
        assert_eq!(std::fs::read(&target).unwrap(), fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discard_rejects_path_traversal_keys() {
        let dir = fresh_state_dir("discard-traversal");
        assert!(super::discard(&dir, "../evil").is_err());
        assert!(super::discard(&dir, "..").is_err());
        assert!(super::discard(&dir, "").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

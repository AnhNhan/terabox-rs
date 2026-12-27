//! Moving bytes *into* the drive: shape choice, block digests, commit, and the resume manifest.
//!
//! Deliberately ignorant of folders, accounts, and the CLI, exactly like [`crate::transfer`] is
//! ignorant of them: it takes a local file and the drive path that file should become, which is what
//! lets one engine serve a single `put`, a folder tree, and any scripted caller. Everything that is a
//! *drive* fact — does the destination exist, is a name already taken, how deep does this tree go —
//! stays in `ops`, because re-deriving it here would mean two answers to the same question.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::error::{Result, TeraBoxError};
use crate::ops::{number_lenient, text};
use crate::progress::{Event, Progress};
use crate::wire::{Part, WireClient};

/// The size at or under which a file travels in one request, or `None` to send every file over the
/// block route.
///
/// **`None` because of the live server.** The single-request endpoint answers `405 Not Allowed`
/// (live-confirmed against `www.terabox.com`; see [`push_single`]), so today every file takes the
/// block route and a small file is simply an upload of one block. Setting this to
/// `Some(ONE_REQUEST_MAX)` re-enables the shortcut with no other change to the engine — the route
/// below is written for exactly that shape.
pub const SINGLE_SHOT_MAX: Option<u64> = None;

/// The size the one-request route was written for: 4 MiB, which is also the base block size, so the
/// two routes meet at the same granularity and a file is never both small enough for one request and
/// split across several.
pub const ONE_REQUEST_MAX: u64 = 4 * 1024 * 1024;

/// Base size of one block. Blocks are read, hashed, and sent one at a time, so this is also the
/// engine's per-file memory ceiling.
pub const BASE_BLOCK: u64 = 4 * 1024 * 1024;

/// How many blocks one upload may have. Past it the block size grows rather than the count, which is
/// how a 10 GB file stays inside the same protocol — see [`block_size`].
pub const MAX_BLOCKS: u64 = 1024;

/// How many times one block is sent before the file gives up. Transport failures only: a request the
/// server answered with an errno is understood, and re-sending identical bytes cannot fix it.
const BLOCK_ATTEMPTS: usize = 3;

/// The field name the block endpoint takes the payload under.
///
/// `file`. The `Filedata` spelling is answered `31023 "param error"`.
const BLOCK_FIELD: &str = "file";

/// Whether a name already in the destination is replaced or worked around.
///
/// `Overwrite` is what `--force` means; `Newcopy` is the default, where a collision is refused by
/// `ops` before any byte moves, so this value only decides what the server does about a name it
/// already holds (live-probed: whether it is honoured at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ondup {
    Newcopy,
    Overwrite,
}

impl Ondup {
    fn param(self) -> &'static str {
        match self {
            Self::Newcopy => "newcopy",
            Self::Overwrite => "overwrite",
        }
    }
}

/// One file to send: where its bytes are, what it should be called in the drive, and how to report.
///
/// A struct rather than a positional list, for the reason [`crate::transfer::Item`] gives: several
/// adjacent strings and an optional sink is exactly how two of them get swapped at a call site.
pub struct Item<'a> {
    /// The local file to read.
    pub local: &'a Path,
    /// The full drive path the finished file will have, leading slash included.
    pub target: &'a str,
    /// Where resume manifests live (`<state dir>/uploads`).
    pub state_dir: &'a Path,
    /// Bytes to send, as the local filesystem reported them.
    pub size: u64,
    pub ondup: Ondup,
    /// The params every drive write carries: the web set plus the desktop dressing that opens the
    /// write gate. Supplied by `ops`, which owns the account and its device identity — the engine
    /// never resolves one, which is what keeps a push from acting as an account nobody chose.
    pub params: &'a [(&'static str, String)],
    pub progress: Option<Progress>,
    /// The run's stop signal — run identity, not request semantics, for the reason
    /// [`crate::transfer::Item::cancel`] gives. A cancelled push leaves the per-block manifest
    /// intact and never commits: the blocks the drive already holds stay held, and a re-run
    /// resumes from them instead of sending the file twice.
    pub cancel: &'a CancellationToken,
}

/// How the file got there. A type rather than a boolean because `--json` reports which route a file
/// took, and a scripted caller that wants to reason about request counts can then do it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Route {
    /// One request holding the whole file.
    Single,
    /// Block multipart plus a commit.
    Chunked,
}

/// What one finished upload reports.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// The drive path the file was actually filed under. Usually the path asked for; on a taken
    /// name the drive renames the arrival (`--force`), and this is the name it chose — what the
    /// commit echoed and the verification read confirmed. `renamed` says which one it is.
    pub target: String,
    /// The drive held that name and the drive filed the bytes elsewhere under it: true when
    /// `target` differs from the path the caller asked for.
    pub renamed: bool,
    pub local: PathBuf,
    pub bytes: u64,
    pub route: Route,
    /// Blocks the server already held when this run started, so a resumed upload can say what it did
    /// not send rather than claiming the whole file.
    pub resumed_blocks: u64,
    /// The digest we computed from the bytes we read.
    pub md5_expected: Option<String>,
    /// What the drive recorded for the new entry, when its answer said.
    pub md5: Option<String>,
    /// A note, never a gate. Reported whenever both values exist — but for chunked files the
    /// recorded value is the block-list creation record, not a digest of our bytes (live-confirmed),
    /// so `Some(false)` on a multi-block upload is expected and means nothing went wrong.
    /// `md5_provenance` names which form the record was recognized as.
    pub md5_matched: Option<bool>,
    /// Which form the drive's recorded md5 was recognized as: the content digest, the chunked
    /// block-list record, or neither. A report, never a gate — `None` when the drive recorded
    /// nothing or we computed nothing.
    pub md5_provenance: Option<crate::digest::Md5Provenance>,
    /// What the drive says the entry's length is, when its answer said.
    pub stored_size: Option<u64>,
    pub fs_id: Option<u64>,
}

impl Outcome {
    /// Bytes this run did not have to send because the manifest proved the server already held them
    /// — the upload mirror of a download's `resumed_from`.
    pub fn resumed_bytes(&self, block_size: u64) -> u64 {
        (self.resumed_blocks * block_size).min(self.bytes)
    }
}

/// Resume state for one upload, keyed by source *and* destination so two runs never share it.
struct Manifest {
    path: PathBuf,
}

impl Manifest {
    /// The manifest for one `(local file, size, mtime, target drive path)` tuple.
    ///
    /// The identity of the *source* is part of the key on purpose: a file that changed between runs
    /// gets a different key, so its old blocks cannot be mistaken for its new ones. A download can
    /// resume from any prefix of bytes; an upload can only resume from bytes that still describe the
    /// same file.
    fn for_upload(state_dir: &Path, local: &Path, size: u64, mtime: i64, target: &str) -> Self {
        // Imported inside the function for the reason `transfer::digest_file` gives: `sha2` and
        // `md-5` re-export different `digest` crate versions, and a module-level `Digest` would put
        // both in scope for every call in the file.
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(local.as_os_str().as_encoded_bytes());
        hasher.update([0u8]);
        hasher.update(size.to_le_bytes());
        hasher.update([0u8]);
        hasher.update(mtime.to_le_bytes());
        hasher.update([0u8]);
        hasher.update(target.as_bytes());
        let key: String = hasher
            .finalize()
            .iter()
            .take(6)
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            path: state_dir.join(format!("{key}.json")),
        }
    }
}

/// What is on the server for one unfinished upload.
///
/// `landed` is index → digest *as the server reported it*, which is what makes a resumed run
/// verifiable: the local file is re-read and re-hashed, and a block whose digest no longer matches
/// the one the server accepted is re-sent rather than trusted.
#[derive(Debug, Serialize, Deserialize)]
struct ResumeRecord {
    /// Absolute path of the source, kept so a manifest can explain itself in a bug report.
    local: String,
    /// The drive path being written.
    target: String,
    size: u64,
    mtime: i64,
    /// The id the server issued for this upload; every block and the commit name it.
    upload_id: String,
    block_size: u64,
    landed: BTreeMap<usize, String>,
}

/// Block size for a file of `size` bytes.
///
/// The server accepts at most [`MAX_BLOCKS`] blocks per upload, so above `1024 * 4 MiB` the block
/// size grows instead of the count: a 10 GB file uploads in ~1024 blocks of ~10 MiB rather than
/// failing at the 4 GiB mark.
pub fn block_size(size: u64) -> u64 {
    let minimum = size.div_ceil(MAX_BLOCKS);
    // Rounded up to whole base blocks, and never below one: a file smaller than a block is still one
    // block, and `0` here would make every offset below a zero-length block.
    minimum.div_ceil(BASE_BLOCK).max(1) * BASE_BLOCK
}

/// Which route one file takes.
///
/// The one-request route is unreachable while `SINGLE_SHOT_MAX` is `None`, and a zero-byte file
/// never takes it either: an empty file is one empty block on the block route, not a request the
/// server refused.
pub fn route_for(size: u64) -> Route {
    match SINGLE_SHOT_MAX {
        Some(max) if size > 0 && size <= max => Route::Single,
        _ => Route::Chunked,
    }
}
/// How many blocks a file of `size` needs at `block`.
fn block_count(size: u64, block: u64) -> usize {
    if size == 0 {
        return 1;
    }
    size.div_ceil(block.max(1)) as usize
}

/// Send one file into the drive and report what arrived.
pub async fn push(wire: &WireClient, item: Item<'_>) -> Result<Outcome> {
    // Before any route is chosen: a run stopped before it started owes no request. The checks
    // between blocks and inside `send_block` catch a stop once bytes are moving.
    if item.cancel.is_cancelled() {
        return Err(TeraBoxError::Cancelled);
    }
    match route_for(item.size) {
        Route::Single => push_single(wire, &item).await,
        Route::Chunked => push_chunked(wire, &item).await,
    }
}

/// The whole file in one request: read, hash, send.
///
/// **Not reachable today.** The live server answers this POST with a front-end `405 Not Allowed`
/// (confirmed on `www.terabox.com`), which is why [`route_for`] sends everything over the block route:
/// a 27-byte file is one block and one commit — two requests where one would have done. The code
/// stays because the endpoint may come back, and because the one-block case below is exactly what
/// this route is a shortcut for.
async fn push_single(wire: &WireClient, item: &Item<'_>) -> Result<Outcome> {
    use md5::Digest;
    let bytes = std::fs::read(item.local).map_err(|e| storage(item.local, e))?;
    let mut digest = md5::Md5::new();
    digest.update(&bytes);
    let expected = hex(&digest.finalize());

    let progress = item.progress.clone();
    if let Some(p) = &progress {
        p.emit(Event::Started {
            id: p.id,
            path: item.target.to_string(),
            size: Some(item.size),
            resumed_from: 0,
        });
    }
    let name = file_name(item.target);
    let mut query = wire.endpoints.web_query();
    query.push(("path", item.target.to_string()));
    query.push(("filename", name.clone()));
    query.push(("size", item.size.to_string()));
    query.push(("method", "post".to_string()));
    query.push(("type", "netdisk".to_string()));
    query.push(("ondup", item.ondup.param().to_string()));

    let value = wire
        .post_multipart(
            wire.endpoints.upload(),
            &query,
            vec![Part {
                field: "file",
                filename: name,
                bytes,
            }],
        )
        .await?;
    check_errno(&value, item.target, "api/upload")?;
    // The whole file moved in one request, so it is announced as one chunk: a bar that saw `Started`
    // and then no bytes would never advance for the most common kind of upload.
    if let Some(p) = &progress {
        p.emit(Event::Chunk {
            id: p.id,
            bytes: item.size,
        });
    }
    let block_list_md5 = crate::digest::block_list_digest(&[expected.as_str()]);
    verify(
        wire,
        item,
        value,
        Some(expected),
        Some(block_list_md5),
        0,
        Route::Single,
    )
    .await
}
/// The block digests and the whole-file digest, from one streamed pass over the source.
///
/// A pass of its own rather than a by-product of sending, because a resumed run cannot say how much
/// of the file the server still holds until every block has been re-hashed and compared: counting the
/// manifest's entries instead of the *matching* ones would start the bar at bytes about to be sent
/// again, and a file edited while its mtime stands still would be committed from digests describing
/// bytes nobody has read since. It costs one local read of the file, 64 KiB at a time — nothing beside
/// the network transfer it is deciding the shape of.
///
/// An empty file is one block with the digest of no bytes, not zero blocks: a commit cannot be handed
/// an empty `block_list`, and an upload of nothing is still an upload of a file.
struct Scan {
    /// One digest per block, in order.
    blocks: Vec<String>,
    /// The digest of every byte in the file, computed in the same pass.
    whole: String,
}

fn scan(local: &Path, size: u64, block: u64) -> Result<Scan> {
    use md5::Digest;
    let mut file = std::fs::File::open(local).map_err(|e| storage(local, e))?;
    let mut blocks = Vec::with_capacity(block_count(size, block));
    let mut whole = md5::Md5::new();
    let mut current = md5::Md5::new();
    let mut filled = 0u64;
    let mut total_read = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|e| storage(local, e))?;
        if read == 0 {
            break;
        }
        total_read += read as u64;
        let mut taken = 0usize;
        while taken < read {
            let room = (block - filled) as usize;
            let want = room.min(read - taken);
            current.update(&buffer[taken..taken + want]);
            whole.update(&buffer[taken..taken + want]);
            taken += want;
            filled += want as u64;
            if filled == block {
                blocks.push(hex(&current.finalize_reset()));
                filled = 0;
            }
        }
    }
    if total_read != size {
        return Err(TeraBoxError::Storage(format!(
            "{}: file size changed during scan (expected {size} bytes, read {total_read})",
            local.display()
        )));
    }
    // A trailing partial block is a block of its own, and an empty file takes this branch with no
    // bytes read at all: the digest of nothing, which is what the server hashes to for it.
    if filled > 0 || blocks.is_empty() {
        blocks.push(hex(&current.finalize_reset()));
    }
    Ok(Scan {
        blocks,
        whole: hex(&whole.finalize()),
    })
}

async fn push_chunked(wire: &WireClient, item: &Item<'_>) -> Result<Outcome> {
    let mtime = mtime_of(item.local)?;
    let block = block_size(item.size);
    let local_path = item.local.to_path_buf();
    let expected_size = item.size;
    let scanned = tokio::task::spawn_blocking(move || scan(&local_path, expected_size, block))
        .await
        .map_err(|e| TeraBoxError::Internal(format!("upload scan join: {e}")))??;
    let count = scanned.blocks.len();
    let manifest = Manifest::for_upload(item.state_dir, item.local, item.size, mtime, item.target);
    let mut record = load(&manifest, item, mtime, block).unwrap_or_else(|| ResumeRecord {
        local: item.local.display().to_string(),
        target: item.target.to_string(),
        size: item.size,
        mtime,
        upload_id: String::new(),
        block_size: block,
        landed: BTreeMap::new(),
    });
    // The manifest's own claim is checked against the bytes on disk first: an entry is a record of
    // what an earlier run had accepted, and only the digest comparison makes it a fact about this
    // file. Positions the file no longer has are dropped with it.
    record.landed.retain(|index, digest| {
        scanned
            .blocks
            .get(*index)
            .is_some_and(|ours| *ours == *digest)
    });

    let mut file = std::fs::File::open(item.local).map_err(|e| storage(item.local, e))?;
    let name = file_name(item.target);
    // Where the blocks go is the server's decision rather than a constant, so it is asked per file,
    // and the upload is opened before anything is sent: the answer names the blocks still wanted,
    // which is what a resumed or repeated upload is measured against.
    let host = upload_host(wire, item).await;
    let needed = precreate(wire, item, &scanned.blocks).await?;
    // Two proofs have to agree before a block is skipped: the manifest's, that these bytes are what
    // an earlier run had accepted, and the drive's, that it still holds them. Blocks are stored under
    // the id that was issued for their upload, so a manifest carried into a fresh id is a claim about
    // bytes the server has already dropped — trusting it on its own commits a file the drive refuses
    // as `errno 31355 "pcs service failed"` (live-confirmed).
    // The upload id is the resume's scope: blocks are accepted under the upload that was opened for
    // them, so an id that changed means the old proof describes bytes the server no longer holds.
    if record.upload_id != needed.upload_id {
        record.landed.clear();
        record.upload_id = needed.upload_id.clone();
    }
    // What the drive asks for by name is not landed, whatever the manifest says; what it does not
    // contradict stands. Both halves are load-bearing: the first is the bug that committed a file the
    // drive had never received, and the second is what makes a resumed run cheap.
    record
        .landed
        .retain(|index, digest| !needed.blocks.names(*index, digest));

    let resumed = record.landed.len() as u64;
    let progress = item.progress.clone();
    if let Some(p) = &progress {
        p.emit(Event::Started {
            id: p.id,
            path: item.target.to_string(),
            size: Some(item.size),
            // Bytes the server was *proved* to hold — by the manifest's digest matching the file and
            // the drive not asking for the block, or by the drive not asking for it at all — rather
            // than bytes an earlier run merely claimed. A bar that started at an unverified figure
            // would sit ahead of the work actually left.
            resumed_from: (resumed * record.block_size).min(item.size),
        });
    }

    for (index, ours) in scanned.blocks.iter().enumerate() {
        // Between blocks: the manifest already records every landed block, so stopping here costs
        // only the blocks not yet sent — and no commit is ever asked for a file the run abandoned.
        if item.cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        if record.landed.contains_key(&index) {
            // The server holds these bytes and its own digest says so; not one request is spent on
            // them again.
            continue;
        }
        let offset = index as u64 * record.block_size;
        let want = (item.size - offset).min(record.block_size) as usize;
        let bytes = read_block(&mut file, item.local, offset, want)?;

        let value = send_block(wire, &host, item, &mut record, index, &name, bytes).await?;
        // The digest the server computed for the block it just took is what the commit re-presents,
        // so it is stored in preference to our own. With no digest in the answer we fall back to the
        // one we computed from the same bytes: a commit cannot be handed a hole, and if the server's
        // own hash of those bytes disagrees, the commit refuses and says so rather than quietly
        // filing a file under a digest nobody checked.
        let reported = text(&value, &["md5"])
            .or_else(|| {
                value
                    .get("block_list")
                    .and_then(|v| v.as_array())
                    .and_then(|list| list.first())
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| ours.clone());
        record.landed.insert(index, reported);
        write_manifest(&manifest, &record)?;
        if let Some(p) = &progress {
            p.emit(Event::Chunk {
                id: p.id,
                bytes: want as u64,
            });
        }
    }

    if record.landed.len() != count {
        return Err(TeraBoxError::Internal(format!(
            "{}: upload ended with {} of {count} blocks accounted for; re-run to resume",
            item.target,
            record.landed.len()
        )));
    }

    let expected = scanned.whole;
    let digests: Vec<&str> = (0..count)
        .map(|index| record.landed[&index].as_str())
        .collect();
    // The creation record the drive should hold is the digest of the block list the commit sends —
    // these digests, in this order — not of the bytes. Predict it from what is actually submitted.
    let block_list_md5 = crate::digest::block_list_digest(&digests);
    let value = commit(wire, item, &record, &digests, mtime).await?;
    let outcome = verify(
        wire,
        item,
        value,
        Some(expected),
        Some(block_list_md5),
        resumed,
        Route::Chunked,
    )
    .await?;
    // The upload is finished: forget the resume state, exactly as a sealed download removes its
    // `.part`. Left behind, a later run would treat the blocks as already-sent for a *different*
    // file that happened to share the key's inputs.
    let _ = std::fs::remove_file(&manifest.path);
    Ok(outcome)
}

/// The host the server wants this file's blocks sent to, from `locateupload`.
///
/// The answer's field name is not worth guessing at, so the client asks the answer instead: the
/// first value anywhere in it that parses as an `http(s)` URL *is* the upload host, under whatever
/// name the service happens to use for it today. Falls back to the API host when the call yields
/// nothing — a fallback that was just refused, but a `405` with a wire dump is a diagnosable failure
/// and a client that cannot name a host at all is a worse one.
async fn upload_host(wire: &WireClient, item: &Item<'_>) -> Url {
    let mut query = item.params.to_vec();
    query.push(("method", "locateupload".to_string()));
    query.push(("path", item.target.to_string()));
    query.push(("esl", "1".to_string()));
    query.push(("ehps", "0".to_string()));
    query.push(("upload_version", "2.0".to_string()));
    let located = match wire.get_json(wire.endpoints.locateupload(), &query).await {
        Ok(value) => first_url(&value),
        Err(e) => {
            tracing::warn!(%e, "locateupload failed; falling back to the API host");
            None
        }
    };
    let host = match located {
        Some(host) => host,
        None => {
            // The whole answer is logged here: this is exactly the drift the wire layer exists to
            // catch, and a shape change in it stops every upload working.
            tracing::warn!(
                "locateupload answered with no upload host; falling back to the API host"
            );
            return wire.endpoints.superfile2();
        }
    };
    // The answer names a host, not an endpoint, so the block path is appended to it: a service that
    // serves the same path on its upload host needs no second code path.
    host.join("rest/2.0/pcs/superfile2").unwrap_or_else(|e| {
        tracing::warn!(%e, "located upload host is unparsable; using the API host");
        wire.endpoints.superfile2()
    })
}

/// The first `http(s)` URL anywhere in a response, searched breadth-first so a top-level field wins
/// over one buried in a nested object.
fn first_url(value: &serde_json::Value) -> Option<Url> {
    let mut queue = std::collections::VecDeque::from([value]);
    while let Some(node) = queue.pop_front() {
        match node {
            serde_json::Value::String(text) => {
                if (text.starts_with("http://") || text.starts_with("https://"))
                    && let Ok(url) = Url::parse(text)
                {
                    return Some(url);
                }
            }
            serde_json::Value::Object(map) => queue.extend(map.values()),
            serde_json::Value::Array(items) => queue.extend(items.iter()),
            _ => {}
        }
    }
    None
}

/// Open the upload: hand the drive this file's block digests and take back the ones it still wants.
///
/// The answer is the resume mechanism, and it is not optional: it is the first call of the upload,
/// and a file whose blocks the drive already holds is answered without any block POST at all. The
/// digest list is what matches, not positions, which is what makes a repeated upload of an unchanged
/// file cheap and an edited file's stale blocks impossible to reuse.
async fn precreate(wire: &WireClient, item: &Item<'_>, digests: &[String]) -> Result<Needed> {
    let mut query = item.params.to_vec();
    query.push(("rtype", "1".to_string()));
    let mut form = vec![
        ("path", item.target.to_string()),
        ("size", item.size.to_string()),
        ("autoinit", "1".to_string()),
        ("target_path", parent_of(item.target)),
        (
            "block_list",
            serde_json::to_string(digests).expect("strings serialise"),
        ),
    ];
    // The collision rule, sent only when the user chose to replace: with no `ondup` the server's
    // own default is to auto-rename the arrival (`hello.txt` became `hello_20261113_132134.txt`,
    // live-confirmed), and a default push must stay byte-identical to the request shape probed
    // working. Collisions on that path are refused client-side before a byte moves, so the server
    // sees its default only on a free name or a race.
    if item.ondup == Ondup::Overwrite {
        form.push(("ondup", item.ondup.param().to_string()));
    }
    let value = wire
        .post_form(
            crate::wire::with_query(wire.endpoints.precreate(), &query),
            form,
        )
        .await?;
    check_errno(&value, item.target, "api/precreate")?;
    Ok(Needed {
        upload_id: text(&value, &["uploadid", "upload_id"]).unwrap_or_default(),
        blocks: Wanted::from_answer(&value),
    })
}

/// What the drive said it still needs.
struct Needed {
    /// The id every later block and the commit name. The drive issues one per upload, so a resumed
    /// run that keeps old blocks has to keep the id they were accepted under too.
    upload_id: String,
    blocks: Wanted,
}

/// Which blocks the drive still wants, in whichever shape its answer happened to use.
///
/// Both spellings are live-confirmed: `block_list: [0, 1]` — the positions — for the request the
/// web flow builds, and `block_list: ["8da0…", "f8d4…"]` — the digests — for the desktop-dressed
/// one. A client that understood only the digest spelling read `[0]` as "the server holds
/// everything" and committed a file it had never sent.
enum Wanted {
    /// Block positions, as `api/precreate` answered them for this request shape.
    Positions(Vec<usize>),
    /// Block digests, as it answered them for the other one.
    Digests(Vec<String>),
    /// The answer said nothing readable. The client then sends every block it has no proof for and
    /// keeps every block it has one: the mistake this shape exists to prevent is reading an
    /// uninterpreted answer either as "send nothing" or as "throw your resume away".
    Unknown,
}

impl Wanted {
    /// Read the drive's answer. Positions win when present — they are what the current request
    /// shape returns — then digests, which an older shape used; an answer that is neither is read
    /// as silence rather than as a demand.
    fn from_answer(value: &serde_json::Value) -> Wanted {
        let list = value.get("block_list").and_then(|v| v.as_array());
        let indices: Vec<usize> = list
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_u64())
                    .map(|n| n as usize)
                    .collect()
            })
            .unwrap_or_default();
        let digests: Vec<String> = list
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().filter(|s| s.len() == 32).map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if !indices.is_empty() {
            Wanted::Positions(indices)
        } else if !digests.is_empty() {
            Wanted::Digests(digests)
        } else {
            Wanted::Unknown
        }
    }

    /// Whether the drive asked for this block by name. `Unknown` names nothing: absence of evidence
    /// is not evidence of absence, and a manifest entry the server never contradicted still stands.
    fn names(&self, index: usize, digest: &str) -> bool {
        match self {
            Self::Positions(list) => list.contains(&index),
            Self::Digests(list) => list.iter().any(|wanted| wanted == digest),
            Self::Unknown => false,
        }
    }
}

/// The folder a drive path sits in. `/a.bin` is in the root, and a path with no slash is not a drive
/// path at all — it is reported as the root rather than guessed at.
pub(crate) fn parent_of(path: &str) -> String {
    match path.rfind('/') {
        Some(0) | None => "/".to_string(),
        Some(at) => path[..at].to_string(),
    }
}

/// Send one block to the located host, retrying transport failures. A refusal the server explained
/// is returned at once: identical bytes cannot change an answer the service already gave.
async fn send_block(
    wire: &WireClient,
    host: &Url,
    item: &Item<'_>,
    record: &mut ResumeRecord,
    index: usize,
    name: &str,
    bytes: Vec<u8>,
) -> Result<serde_json::Value> {
    let mut attempt = 0;
    loop {
        if item.cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        attempt += 1;
        // The block endpoint is dressed with the web params — `app_id`, `channel=dubox`,
        // `clienttype=0`, `web=1` — and not with the desktop params the JSON drive calls want.
        // Live-confirmed: the desktop spelling of this POST is answered `400 31023 "param error"`,
        // and `type=netdisk` and `partoffset` are not part of the accepted request either.
        let mut query = wire.endpoints.web_query();
        query.push(("method", "upload".to_string()));
        query.push(("path", item.target.to_string()));
        // The first block names the upload `0` rather than nothing at all: an empty `uploadid` is
        // itself a param error, and the answer hands back the id the rest of them use.
        query.push((
            "uploadid",
            if record.upload_id.is_empty() {
                "0".to_string()
            } else {
                record.upload_id.clone()
            },
        ));
        query.push(("partseq", index.to_string()));
        // The select drops the in-flight block POST the moment the run is cancelled: a 4 MiB
        // multipart body must not keep uploading for a run nobody is waiting on.
        let sent = tokio::select! {
            sent = wire.post_multipart(
                host.clone(),
                &query,
                vec![Part {
                    field: BLOCK_FIELD,
                    filename: name.to_string(),
                    bytes: bytes.clone(),
                }],
            ) => sent,
            _ = item.cancel.cancelled() => return Err(TeraBoxError::Cancelled),
        };
        match sent {
            Ok(value) => {
                check_errno(&value, item.target, "superfile2")?;
                // The first block's answer names the upload; later blocks echo the same id.
                if record.upload_id.is_empty() {
                    record.upload_id = text(&value, &["uploadid"]).unwrap_or_default();
                }
                return Ok(value);
            }
            Err(e) if attempt < BLOCK_ATTEMPTS && retryable(&e) => {
                tracing::warn!(
                    error = %e,
                    block = index,
                    attempt,
                    "block send failed at the transport level; resending"
                );
                tokio::select! {
                    _ = item.cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500 * attempt as u64)) => {}
                }
            }
            Err(e) => return Err(e),
        }
    }
}

/// Finalise the file: hand the drive its own digests, in order, under the path and length they
/// describe.
///
/// There is no upload session to name. The request is keyed by `path`, `size` and `block_list`, and
/// dressed with the web param set (`rtype=1`): a
/// commit sent with the desktop params and an empty `uploadid` is answered `errno 2 "param err"`
/// (live-confirmed), which is the refusal that showed this protocol has no upload id at all.
async fn commit(
    wire: &WireClient,
    item: &Item<'_>,
    record: &ResumeRecord,
    digests: &[&str],
    mtime: i64,
) -> Result<serde_json::Value> {
    let mut query = wire.endpoints.web_query();
    query.push(("a", "commit".to_string()));
    query.push(("rtype", "1".to_string()));
    let url = crate::wire::with_query(wire.endpoints.create(), &query);
    let mut form = vec![
        ("path", item.target.to_string()),
        ("size", item.size.to_string()),
        ("target_path", parent_of(item.target)),
        ("local_mtime", mtime.to_string()),
        (
            "block_list",
            serde_json::to_string(digests).expect("strings serialise"),
        ),
    ];
    // Named only if some version of this protocol does hand out an id: naming one the service never
    // issued is exactly what the refusal above was about.
    if !record.upload_id.is_empty() {
        form.push(("uploadid", record.upload_id.clone()));
    }
    // The replace rides the open and the commit alike, for the same reason: sent only when the
    // user asked, so a default commit stays the exact request that was probed good. `method=post`
    // joins it on this path only — a hypothesis under live probe: the commit that renamed instead
    // of replacing omitted the verb the folder-creating call carries in its body.
    if item.ondup == Ondup::Overwrite {
        form.push(("ondup", item.ondup.param().to_string()));
        form.push(("method", "post".to_string()));
    }
    let value = wire.post_form(url, form).await?;
    check_errno(&value, item.target, "api/create")?;
    Ok(value)
}

/// Ask the drive what it stored, and fail if the length is not the length we sent.
///
/// The commit's own answer is not where this is read. Live-confirmed: `api/create` reports `size: 0`
/// for a committed *file* even when the drive holds every byte — `ls` showed the 4.2 MiB arriving
/// correctly — so a gate on that field would fail a complete upload. `api/filemetas` is the call whose
/// `size` this client already trusts everywhere else: it is what a download is measured against. One
/// read per file, after the commit, is the whole cost of not believing a field known to be wrong.
///
/// Length is the gate and the digest is only a note. On the download side the recorded md5 was shown
/// not to describe the served bytes; here the server's recorded value was shown not to be a digest at
/// all (`0a555ebe7s233e894f094690a7467aab` — 32 characters, and an `s` among them), so a match could
/// not gate anything and a mismatch must not fail a file that arrived whole.
async fn verify(
    wire: &WireClient,
    item: &Item<'_>,
    committed: serde_json::Value,
    expected: Option<String>,
    block_list_md5: Option<String>,
    resumed_blocks: u64,
    route: Route,
) -> Result<Outcome> {
    let entry = first_entry(&committed);
    // Where the drive says it filed the bytes, from the commit's own echo. On a free name that is
    // the path we asked for; on a taken one the drive renames the arrival and echoes the name it
    // chose (live-confirmed: `--force` on an occupied name came back as `hello_20261113_132319.txt`
    // while the old file sat unchanged at the requested path). Verification must follow the bytes,
    // not the wish: reading the listing of the old occupant is how a renamed upload once looked
    // like a replacement that had not happened.
    let landed_at = text(&entry, &["path"]).unwrap_or_else(|| item.target.to_string());
    let renamed = landed_at != item.target;
    if renamed && let Some(p) = &item.progress {
        p.emit(Event::Note {
            message: format!(
                "{}: the drive kept the existing file and filed this upload as {landed_at}",
                item.target
            ),
        });
    }
    let mut query = wire.endpoints.web_query();
    query.push(("target", serde_json::json!([landed_at]).to_string()));
    let value = wire.get_json(wire.endpoints.filemetas(), &query).await?;
    let stored = first_entry(&value);
    if stored
        .get("errno")
        .and_then(|v| v.as_i64())
        .is_some_and(|code| code == -9)
    {
        // The commit said yes and the drive lists nothing. Not a quirk to report around: the file the
        // user asked for is not there.
        return Err(TeraBoxError::Internal(format!(
            "{landed_at}: the drive committed the upload and then listed no such file"
        )));
    }
    let stored_size = number_lenient(&stored, &["size", "fs_size"]);
    gate_length(item, stored_size)?;
    // Prefer what the drive's listing records; fall back to what the commit answered, which is
    // where the fs_id lives.
    let md5 = text(&stored, &["md5"]).or_else(|| text(&entry, &["md5"]));
    let md5_matched = match (&md5, &expected) {
        (Some(seen), Some(ours)) => Some(*seen == *ours),
        _ => None,
    };
    // Name the form of the recorded value rather than leaving a mismatch unexplained: a chunked
    // entry records `md5(JSON.stringify(block_list))` over the digests the commit actually sent, so
    // that prediction is handed in by the caller. A report, never a gate — length already decided.
    let md5_provenance = crate::digest::classify(
        md5.as_deref(),
        expected.as_deref(),
        block_list_md5.as_deref(),
    );
    // The digest is a note, never a gate — and the live service proved why the hard way. A clean
    // 12 MiB three-block upload (`errno 0` at commit, every block digest agreeing) came back from
    // `filemetas` with a recorded md5 that is not the md5 of the bytes: for chunked files the
    // recorded value is the block-list creation record (confirmed 2026-11-27), the same fact the
    // download invariant lives with. One-block files *do* match, which is tempting and wrong. What keeps a silently-renamed
    // `--force` from being reported as a replacement is not the digest at all: it is that the
    // commit echoes the path the bytes were actually filed under, and this read follows the echo
    // (`renamed`), so the old occupant of the requested name is never mistaken for the upload.
    Ok(Outcome {
        target: text(&stored, &["path"]).unwrap_or(landed_at.clone()),
        renamed,
        local: item.local.to_path_buf(),
        bytes: item.size,
        route,
        resumed_blocks,
        md5_expected: expected,
        md5,
        md5_matched,
        md5_provenance,
        stored_size,
        fs_id: number_lenient(&entry, &["fs_id", "fsid"])
            .or_else(|| number_lenient(&stored, &["fs_id", "fsid"])),
    })
}

/// The one integrity gate an upload gets: the bytes the drive holds must be the bytes we hashed.
fn gate_length(item: &Item<'_>, stored: Option<u64>) -> Result<()> {
    if let Some(stored) = stored
        && stored != item.size
    {
        return Err(TeraBoxError::Internal(format!(
            "{}: the drive recorded {stored} of {} bytes",
            item.target, item.size
        )));
    }
    Ok(())
}

/// The name a finished file is stored under, as the last segment of the drive path. A path with no
/// usable final segment cannot name a file, and "upload" is what the request says rather than a
/// guess at what the user meant.
fn file_name(target: &str) -> String {
    target
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("upload")
        .to_string()
}

/// Whether a failed request is worth re-sending: transport, timeouts, and the server's own
/// retryable statuses. An API errno is not — identical bytes cannot fix a rejected request.
fn retryable(e: &TeraBoxError) -> bool {
    match e {
        TeraBoxError::Network(_) | TeraBoxError::Stalled { .. } => true,
        TeraBoxError::HttpStatus { status, .. } => {
            matches!(status, 408 | 425 | 429 | 500..=599)
        }
        _ => false,
    }
}

/// A 200 can carry a refusal, and this API answers refusals that way. Unmapped codes keep their
/// number so drift stays visible instead of being guessed into an existing variant.
fn check_errno(value: &serde_json::Value, target: &str, endpoint: &str) -> Result<()> {
    let errno = value
        .get("errno")
        .or_else(|| value.get("error_code"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if errno == 0 {
        return Ok(());
    }
    Err(match errno {
        -6 => TeraBoxError::AuthExpired,
        2 => TeraBoxError::Server {
            errno,
            message: format!("{target}: the destination folder does not exist ({endpoint})"),
        },
        120 => TeraBoxError::QuotaExceeded,
        _ => TeraBoxError::Server {
            errno,
            // The path leads the message: a folder of 500 files reports one refusal among them, and
            // `--json` carries the message as the whole explanation for a single-file run.
            message: format!(
                "{target}: {}",
                text(value, &["error_msg", "msg", "message"])
                    .unwrap_or_else(|| { format!("{endpoint} refused") })
            ),
        },
    })
}

/// The entry a write answer describes: some shapes put it at the top level, others in `info[0]`.
fn first_entry(value: &serde_json::Value) -> serde_json::Value {
    value
        .get("info")
        .and_then(|v| v.as_array())
        .and_then(|list| list.first())
        .cloned()
        .unwrap_or_else(|| value.clone())
}

/// The resume record for this exact file, if one exists and still describes the same bytes.
///
/// A `block_size` that differs means the server-side accounting we recorded is for a different
/// split of the file, so the manifest is discarded rather than continued.
fn load(manifest: &Manifest, item: &Item<'_>, mtime: i64, block: u64) -> Option<ResumeRecord> {
    let raw = std::fs::read(&manifest.path).ok()?;
    let record: ResumeRecord = serde_json::from_slice(&raw).ok()?;
    (record.size == item.size
        && record.mtime == mtime
        && record.target == item.target
        && record.block_size == block)
        .then_some(record)
}

/// Write the manifest so a kill costs the block in flight, not the whole file. Written through a
/// temporary and renamed: a half-written manifest would be read as a corrupt one, and the safe
/// reading of a corrupt manifest is "throw away 10 GB of uploaded blocks".
fn write_manifest(manifest: &Manifest, record: &ResumeRecord) -> Result<()> {
    if let Some(dir) = manifest.path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| storage(dir, e))?;
    }
    let temp = manifest.path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(record).map_err(|e| TeraBoxError::Internal(e.to_string()))?;
    std::fs::write(&temp, bytes).map_err(|e| storage(&temp, e))?;
    std::fs::rename(&temp, &manifest.path).map_err(|e| storage(&manifest.path, e))
}

fn read_block(file: &mut std::fs::File, local: &Path, offset: u64, want: usize) -> Result<Vec<u8>> {
    if want == 0 {
        return Ok(Vec::new());
    }
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| storage(local, e))?;
    let mut buffer = Vec::with_capacity(want);
    file.by_ref()
        .take(want as u64)
        .read_to_end(&mut buffer)
        .map_err(|e| storage(local, e))?;
    if buffer.len() != want {
        // The file shrank under us mid-upload. Not a transport problem and not resumable: the
        // digests we already sent describe a file that no longer exists.
        return Err(TeraBoxError::Storage(format!(
            "{}: the source changed mid-upload, asked for {want} bytes at {offset} and got {}",
            local.display(),
            buffer.len()
        )));
    }
    Ok(buffer)
}

fn storage(path: &Path, e: std::io::Error) -> TeraBoxError {
    TeraBoxError::Storage(format!("{}: {e}", path.display()))
}

fn mtime_of(path: &Path) -> Result<i64> {
    Ok(std::fs::metadata(path)
        .map_err(|e| storage(path, e))?
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0))
}

/// Key prefix distinguishing upload manifests in the unified [`crate::transfer::Job`] inventory.
pub const KEY_PREFIX: &str = "upload:";

/// Every incomplete upload left in `<state_dir>/uploads`, newest activity first.
pub fn incomplete(state_dir: &Path) -> Vec<crate::transfer::Job> {
    let dir = state_dir.join("uploads");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut jobs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().map(|s| s.to_string_lossy().into_owned()) else {
            continue;
        };
        let key = format!("{KEY_PREFIX}{stem}");
        let age_secs = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|when| when.elapsed().ok())
            .map(|since| since.as_secs());
        let record = std::fs::read(&path)
            .ok()
            .and_then(|raw| serde_json::from_slice::<ResumeRecord>(&raw).ok());

        let Some(record) = record else {
            jobs.push(crate::transfer::Job {
                key,
                direction: crate::transfer::Direction::Upload,
                target: None,
                local: None,
                bytes_present: 0,
                expected: None,
                spanned: false,
                age_secs,
                state: crate::transfer::State::Unclaimed,
                source: None,
            });
            continue;
        };

        let bytes_present: u64 = record
            .landed
            .keys()
            .map(|&idx| {
                let offset = (idx as u64).saturating_mul(record.block_size);
                if offset < record.size {
                    (record.size - offset).min(record.block_size)
                } else {
                    0
                }
            })
            .sum();

        let local_path = PathBuf::from(&record.local);
        let state = match std::fs::metadata(&local_path) {
            Ok(meta) if meta.is_file() => {
                if meta.len() == record.size && mtime_of(&local_path).ok() == Some(record.mtime) {
                    crate::transfer::State::Resumable
                } else {
                    crate::transfer::State::WillRefetch
                }
            }
            _ => crate::transfer::State::Orphaned,
        };

        jobs.push(crate::transfer::Job {
            key,
            direction: crate::transfer::Direction::Upload,
            target: Some(PathBuf::from(&record.target)),
            local: Some(local_path),
            bytes_present,
            expected: Some(record.size),
            spanned: false,
            age_secs,
            state,
            source: None,
        });
    }
    jobs.sort_by_key(|job| job.age_secs.unwrap_or(u64::MAX));
    jobs
}

/// Remove the manifest of one incomplete upload. Only ever called for a row `incomplete` named
/// first.
pub fn discard(state_dir: &Path, key: &str) -> std::io::Result<()> {
    let stem = key.strip_prefix(KEY_PREFIX).unwrap_or(key);
    if stem.is_empty()
        || stem == "."
        || stem == ".."
        || stem.contains('/')
        || stem.contains('\\')
        || stem.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid upload key: {key}"),
        ));
    }
    let path = state_dir.join("uploads").join(format!("{stem}.json"));
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        return Err(e);
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::endpoints::Endpoints;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Respond, ResponseTemplate};

    const MIB: u64 = 1024 * 1024;
    /// The id the mock drive issues; resume fixtures name it so their claims survive (or change it
    /// so they do not, which is the other test).
    const UP: &str = "U1";

    /// A token nobody cancels, for the fixtures that are not about stopping. Lazy because
    /// `CancellationToken::new` is not const; one per process, never leaked per test.
    static NEVER_CANCELLED: std::sync::LazyLock<CancellationToken> =
        std::sync::LazyLock::new(CancellationToken::new);

    fn sandbox(tag: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("terabox-upload-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("sandbox");
        root
    }

    /// A file of `size` bytes whose content varies through the range, so no two blocks of it are
    /// interchangeable and a resumed run that skipped the wrong one would show up.
    fn make_file(at: &Path, size: usize) -> Vec<u8> {
        let bytes: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        std::fs::write(at, &bytes).expect("write source");
        bytes
    }

    fn md5(bytes: &[u8]) -> String {
        use md5::Digest;
        let mut hasher = md5::Md5::new();
        hasher.update(bytes);
        hex(&hasher.finalize())
    }

    async fn wire(server: &MockServer) -> WireClient {
        WireClient::new(
            Endpoints {
                host: url::Url::parse(&server.uri()).expect("mock url"),
            },
            None,
        )
        .await
        .expect("wire")
    }

    /// The params `ops` hands every push (the desktop dressing); the block and commit routes dress
    /// themselves.
    fn params() -> Vec<(&'static str, String)> {
        vec![("app_id", crate::wire::endpoints::APP_ID.to_string())]
    }

    fn item<'a>(
        local: &'a Path,
        target: &'a str,
        state: &'a Path,
        params: &'a [(&'static str, String)],
        size: u64,
    ) -> Item<'a> {
        Item {
            local,
            target,
            state_dir: state,
            size,
            ondup: Ondup::Newcopy,
            params,
            progress: None,
            cancel: &NEVER_CANCELLED,
        }
    }

    /// The block answer the drive actually gives: the digest it computed for the block it just
    /// took. One digest per `partseq`, so a test can tell the commit's digests apart.
    #[derive(Clone)]
    struct PerBlock;

    impl Respond for PerBlock {
        fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
            let seq = request
                .url
                .query_pairs()
                .find(|(k, _)| k == "partseq")
                .map(|(_, v)| v.to_string())
                .unwrap_or_default();
            let digest = format!("{}{}", seq, "0".repeat(32 - seq.len().min(32)));
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"errno": 0, "md5": digest}))
        }
    }

    /// The five endpoints one chunked upload traverses, in the order the engine walks them.
    /// `precreate` and `filemetas` are per-test: they are the answers that decide what is still
    /// wanted and what landed. The commit answer carries `size: 0` and no path — exactly what the
    /// live service returns for a file — because the length check must not read it.
    async fn mount_flow(
        server: &MockServer,
        precreate: serde_json::Value,
        filemetas: serde_json::Value,
    ) {
        Mock::given(method("GET"))
            .and(path("/rest/2.0/pcs/file"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0, "servers": [{"server": server.uri()}],
            })))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/precreate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(precreate))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/2.0/pcs/superfile2"))
            .respond_with(PerBlock)
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/create"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errno": 0, "fs_id": 42, "size": 0})),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/filemetas"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filemetas))
            .mount(server)
            .await;
    }

    /// A healthy drive listing the committed file at exactly the length we sent.
    fn drive_lists(path: &str, size: u64) -> serde_json::Value {
        serde_json::json!({"errno": 0, "info": [{"path": path, "isdir": 0, "size": size}]})
    }

    /// The upload as the live server runs it today: no open call, an id from `precreate`, the
    /// located host for every block, a commit the drive answers with `size: 0`, and the length read
    /// back from `filemetas`.
    async fn push_ok(local: &Path, target: &str, uploads: &Path, size: u64) -> Outcome {
        let server = MockServer::start().await;
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP}),
            drive_lists(target, size),
        )
        .await;
        let params = params();
        push(
            &wire(&server).await,
            item(local, target, uploads, &params, size),
        )
        .await
        .expect("push")
    }

    #[test]
    fn every_size_takes_the_block_route_while_the_shortcut_is_disabled() {
        // The single-request endpoint is answered 405 by the live server, so the threshold is
        // `None` and every file — a 5-byte text file as much as a 10 GB one — is an upload whose
        // first block happens to be its only one.
        assert!(SINGLE_SHOT_MAX.is_none());
        assert_eq!(route_for(0), Route::Chunked);
        assert_eq!(route_for(ONE_REQUEST_MAX), Route::Chunked);
        assert_eq!(route_for(100 * ONE_REQUEST_MAX), Route::Chunked);
        // The routes were designed to meet at one granularity.
        assert_eq!(ONE_REQUEST_MAX, BASE_BLOCK);
    }

    #[test]
    fn blocks_grow_past_the_count_ceiling_instead_of_failing_at_it() {
        assert_eq!(
            block_size(0),
            BASE_BLOCK,
            "an empty file is one empty block"
        );
        assert_eq!(
            block_size(BASE_BLOCK + 1),
            BASE_BLOCK,
            "5 MiB: still base blocks"
        );
        assert_eq!(block_size(4 * 1024 * MIB), BASE_BLOCK, "4 GiB fits in 1024");
        assert_eq!(
            block_size(4 * 1024 * MIB + 1),
            2 * BASE_BLOCK,
            "one byte past it"
        );
        assert_eq!(block_size(10 * 1024 * MIB), 3 * BASE_BLOCK);
        // Whatever the size, the file has to fit in the server's block count.
        for size in [
            BASE_BLOCK + 1,
            4 * 1024 * MIB,
            10 * 1024 * MIB,
            100 * 1024 * MIB,
        ] {
            let blocks = block_count(size, block_size(size)) as u64;
            assert!(
                blocks <= MAX_BLOCKS,
                "{size} bytes would need {blocks} blocks"
            );
        }
    }

    #[test]
    fn the_resume_key_moves_with_the_source_or_the_destination() {
        let root = sandbox("key");
        let local = root.join("a.bin");
        std::fs::write(&local, b"hello").expect("write");
        let state = root.join("uploads");
        let key = |mtime: i64, size: u64, target: &str| {
            Manifest::for_upload(&state, &local, size, mtime, target)
                .path
                .to_string_lossy()
                .to_string()
        };
        assert_eq!(
            key(1, 5, "/a.bin"),
            key(1, 5, "/a.bin"),
            "same file, same job"
        );
        // A rewritten source is a different file: its landed blocks describe bytes that no longer
        // exist, so resuming from them would commit the wrong digests.
        assert_ne!(key(1, 5, "/a.bin"), key(2, 5, "/a.bin"));
        assert_ne!(key(1, 5, "/a.bin"), key(1, 6, "/a.bin"));
        // The same bytes sent to a different folder are a different upload and a different commit.
        assert_ne!(key(1, 5, "/a.bin"), key(1, 5, "/other/a.bin"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_folder_of_a_drive_path_is_its_parent() {
        assert_eq!(parent_of("/a.bin"), "/");
        assert_eq!(parent_of("/docs/a.bin"), "/docs");
        // A path with no slash is not a drive path; the root is the honest answer, not a guess.
        assert_eq!(parent_of("a.bin"), "/");
    }

    #[test]
    fn a_name_is_taken_from_the_end_of_the_drive_path() {
        assert_eq!(file_name("/docs/report.pdf"), "report.pdf");
        assert_eq!(file_name("/"), "upload", "the root names no file");
        assert_eq!(
            file_name("/docs/"),
            "upload",
            "a trailing slash is not a name"
        );
    }

    #[test]
    fn only_a_transport_failure_is_worth_a_second_copy_of_the_same_bytes() {
        assert!(retryable(&TeraBoxError::Stalled { idle_secs: 60 }));
        assert!(retryable(&TeraBoxError::HttpStatus {
            status: 503,
            snippet: String::new()
        }));
        // The server understood and rejected these; identical bytes cannot change its mind.
        assert!(!retryable(&TeraBoxError::HttpStatus {
            status: 400,
            snippet: String::new()
        }));
        assert!(!retryable(&TeraBoxError::QuotaExceeded));
        assert!(!retryable(&TeraBoxError::AuthExpired));
    }

    #[test]
    fn a_refusal_keeps_the_number_the_server_gave_it() {
        let unmapped = check_errno(
            &serde_json::json!({"errno": 4009, "error_msg": "no"}),
            "/a.bin",
            "api/upload",
        )
        .unwrap_err();
        assert!(
            matches!(&unmapped, TeraBoxError::Server { errno, .. } if *errno == 4009),
            "an unknown code must stay visible: {unmapped}"
        );
        for (errno, expected) in [(-6_i64, "AuthExpired"), (120, "QuotaExceeded")] {
            let error = check_errno(&serde_json::json!({"errno": errno}), "/a.bin", "api/upload")
                .unwrap_err();
            assert_eq!(error.kind(), expected, "errno {errno}");
        }
        // The path leads the message: in a folder of 500, one refusal has to say whose it is.
        let named = check_errno(
            &serde_json::json!({"errno": 4009}),
            "/docs/a.bin",
            "superfile2",
        )
        .unwrap_err()
        .to_string();
        assert!(named.contains("/docs/a.bin:"), "{named}");
        assert!(check_errno(&serde_json::json!({"errno": 0}), "/a.bin", "api/upload").is_ok());
    }

    #[test]
    fn the_needed_answer_reads_both_spellings_and_trusts_neither_absence() {
        // The live server has answered the same field with block positions for one request shape
        // and digests for another; an answer that is neither says nothing, and nothing must not be
        // read as "hold everything" (that read once uploaded zero bytes) or as "throw the resume
        // away" (which would make every resume a re-upload).
        let positions = Wanted::from_answer(&serde_json::json!({"block_list": [0, 1]}));
        assert!(positions.names(0, "x") && positions.names(1, "x") && !positions.names(2, "x"));
        let digests = Wanted::from_answer(
            &serde_json::json!({"block_list": ["8da0980a886b4a3722900f4131f742dc"]}),
        );
        assert!(digests.names(7, "8da0980a886b4a3722900f4131f742dc"));
        assert!(!digests.names(7, "other"));
        for silent in [
            serde_json::json!({}),
            serde_json::json!({"block_list": []}),
            serde_json::json!({"block_list": ["not a digest"]}),
        ] {
            let wanted = Wanted::from_answer(&silent);
            assert!(matches!(wanted, Wanted::Unknown), "{silent}");
            assert!(!wanted.names(0, "any"), "absence is not a demand");
        }
    }

    #[tokio::test]
    async fn a_small_file_uploads_as_one_block_and_a_commit() {
        let root = sandbox("one-block");
        let local = root.join("a.txt");
        std::fs::write(&local, b"hello").expect("write source");
        let uploads = root.join("uploads");
        let outcome = push_ok(&local, "/a.txt", &uploads, 5).await;
        assert_eq!(outcome.route, Route::Chunked);
        assert_eq!(outcome.bytes, 5);
        assert_eq!(outcome.target, "/a.txt");
        // Finished: the resume state is gone, as a sealed download removes its `.part`.
        assert!(
            std::fs::read_dir(&uploads).map_or(true, |mut d| d.next().is_none()),
            "a completed upload leaves no manifest behind"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_large_file_walks_the_flow_the_live_server_accepts() {
        let server = MockServer::start().await;
        let size = (5 * MIB) as usize;
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP}),
            drive_lists("/big.bin", size as u64),
        )
        .await;
        let root = sandbox("flow");
        let local = root.join("big.bin");
        let bytes = make_file(&local, size);
        let uploads = root.join("uploads");
        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/big.bin", &uploads, &params, size as u64),
        )
        .await
        .expect("push");
        assert_eq!(outcome.md5_expected.as_deref(), Some(md5(&bytes).as_str()));

        let requests = server.received_requests().await.expect("requests");
        let at = |want: &str| requests.iter().filter(|r| r.url.path() == want).count();
        // One locate, one open, two blocks, one commit, one verification read — no other way
        // through is left standing.
        assert_eq!(at("/rest/2.0/pcs/file"), 1, "the upload host is located");
        assert_eq!(at("/api/precreate"), 1);
        assert_eq!(at("/rest/2.0/pcs/superfile2"), 2);
        assert_eq!(at("/api/create"), 1);
        assert_eq!(at("/api/filemetas"), 1, "the drive is asked what it stored");

        let blocks: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .collect();
        let param = |r: &wiremock::Request, key: &str| -> String {
            r.url
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        assert_eq!(param(blocks[0], "partseq"), "0");
        assert_eq!(param(blocks[1], "partseq"), "1");
        // Both blocks carry the id `precreate` issued — an empty one is refused outright.
        for block in &blocks {
            assert_eq!(param(block, "uploadid"), UP);
            // The dress the drive accepts for block POSTs is the web set: the desktop params
            // earned `400 31023 "param error"` (live-confirmed), so a regression here is loud.
            assert_eq!(param(block, "clienttype"), "0");
            assert_eq!(param(block, "channel"), "dubox");
            assert_eq!(param(block, "web"), "1");
            assert!(
                !block.url.query_pairs().any(|(k, _)| k == "devuid"),
                "blocks must not ride the desktop dressing"
            );
        }
        // The payload travels as a multipart `file` part under the drive name.
        let body = String::from_utf8_lossy(&blocks[0].body);
        assert!(body.contains("name=\"file\""), "{body}");
        assert!(body.contains("filename=\"big.bin\""));

        // The commit: web-dressed, `a=commit`, and keyed by path + size + the server's own
        // digests in block order — the two `PerBlock` answers, `0…` then `1…`.
        let commit = requests
            .iter()
            .find(|r| r.url.path() == "/api/create")
            .expect("a commit");
        assert_eq!(param(commit, "a"), "commit");
        assert_eq!(param(commit, "rtype"), "1");
        assert_eq!(
            param(commit, "clienttype"),
            "0",
            "commit is web-dressed too"
        );
        let form: Vec<(String, String)> = url::form_urlencoded::parse(&commit.body)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let field = |name: &str| {
            form.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        assert_eq!(field("path"), "/big.bin");
        assert_eq!(field("target_path"), "/");
        assert_eq!(field("size"), size.to_string());
        assert_eq!(field("uploadid"), UP);
        assert!(
            !field("local_mtime").is_empty(),
            "the source's mtime rides along"
        );
        // The `PerBlock` fixture answers block `n` with the digest `"n"` padded to 32.
        let zero = "0".repeat(32);
        let one = format!("1{}", "0".repeat(31));
        assert_eq!(
            field("block_list"),
            serde_json::json!([zero, one]).to_string(),
            "the digests the server reported, in order"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A manifest as an interrupted run would have left it.
    fn seed_manifest(
        uploads: &Path,
        local: &Path,
        target: &str,
        size: u64,
        mtime: i64,
        upload_id: &str,
        landed: Vec<(usize, String)>,
    ) {
        let manifest = Manifest::for_upload(uploads, local, size, mtime, target);
        write_manifest(
            &manifest,
            &ResumeRecord {
                local: local.display().to_string(),
                target: target.to_string(),
                size,
                mtime,
                upload_id: upload_id.to_string(),
                block_size: BASE_BLOCK,
                landed: landed.into_iter().collect(),
            },
        )
        .expect("manifest");
    }

    #[tokio::test]
    async fn a_resumed_run_sends_only_the_blocks_the_drive_asks_for() {
        let server = MockServer::start().await;
        let size = (5 * MIB) as usize;
        // The drive names block 1 as still wanted — block 0 it holds, and says so.
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP, "block_list": [1]}),
            drive_lists("/big.bin", size as u64),
        )
        .await;
        let root = sandbox("resume");
        let local = root.join("big.bin");
        let bytes = make_file(&local, size);
        let uploads = root.join("uploads");
        let mtime = mtime_of(&local).expect("mtime");
        seed_manifest(
            &uploads,
            &local,
            "/big.bin",
            size as u64,
            mtime,
            UP,
            vec![(0, md5(&bytes[..BASE_BLOCK as usize]))],
        );

        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/big.bin", &uploads, &params, size as u64),
        )
        .await
        .expect("resumed push");
        assert_eq!(
            outcome.resumed_blocks, 1,
            "one block was proven to be up there"
        );

        let blocks: Vec<_> = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .collect();
        assert_eq!(blocks.len(), 1, "the held block is not sent again");
        assert_eq!(
            blocks[0]
                .url
                .query_pairs()
                .find(|(k, _)| k == "partseq")
                .map(|(_, v)| v.to_string())
                .as_deref(),
            Some("1")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A push stopped between blocks: the manifest keeps the block the drive already took, and no
    /// commit is asked for a file the run abandoned — the same state a killed push leaves, which is
    /// what makes a re-run resume from the landed blocks instead of sending the file twice. The
    /// reporter is the trigger because `Chunk` fires only after the block's landing is written to
    /// the manifest: no sleep, no race with the upload.
    #[tokio::test]
    async fn a_cancelled_push_keeps_its_landed_blocks_and_never_commits() {
        let server = MockServer::start().await;
        let size = (5 * MIB) as usize;
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP, "block_list": [0, 1]}),
            drive_lists("/big.bin", size as u64),
        )
        .await;
        let root = sandbox("cancel-blocks");
        let local = root.join("big.bin");
        make_file(&local, size);
        let uploads = root.join("uploads");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let reporter: crate::progress::Reporter = std::sync::Arc::new(move |event| {
            if matches!(event, Event::Chunk { .. }) {
                stop.cancel();
            }
        });
        let params = params();
        let mut item = item(&local, "/big.bin", &uploads, &params, size as u64);
        item.cancel = &cancel;
        item.progress = Some(Progress {
            report: reporter,
            id: 1,
        });

        let error = push(&wire(&server).await, item)
            .await
            .expect_err("the run was stopped between blocks");
        assert!(matches!(error, TeraBoxError::Cancelled), "got {error:?}");

        let requests = server.received_requests().await.expect("requests");
        let blocks: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .collect();
        assert_eq!(blocks.len(), 1, "only the first block went up");
        assert!(
            !requests.iter().any(|r| r.url.path() == "/api/create"),
            "a cancelled push never commits"
        );

        // The manifest keeps the landed block's digest — the server's own — and claims nothing
        // about the block that never went up.
        let mtime = mtime_of(&local).expect("mtime");
        let manifest = Manifest::for_upload(&uploads, &local, size as u64, mtime, "/big.bin");
        let record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest.path).expect("manifest kept"))
                .expect("json");
        assert_eq!(
            record["landed"]["0"],
            serde_json::json!("0".repeat(32)),
            "the first block's landing is recorded"
        );
        assert!(
            record["landed"].get("1").is_none(),
            "the block never sent is not claimed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_fresh_upload_id_discards_what_the_old_session_held() {
        let server = MockServer::start().await;
        let size = (5 * MIB) as usize;
        // A new id: the drive's upload session expired or was never ours to keep, so the old
        // manifest — every byte of it — describes blocks this id has never seen. Trusting it
        // commits a file from digests the server has dropped: `errno 31355` (live-confirmed).
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": "U2", "block_list": [0, 1]}),
            drive_lists("/big.bin", size as u64),
        )
        .await;
        let root = sandbox("newid");
        let local = root.join("big.bin");
        let bytes = make_file(&local, size);
        let uploads = root.join("uploads");
        let mtime = mtime_of(&local).expect("mtime");
        seed_manifest(
            &uploads,
            &local,
            "/big.bin",
            size as u64,
            mtime,
            "OLD",
            vec![(0, md5(&bytes[..BASE_BLOCK as usize]))],
        );

        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/big.bin", &uploads, &params, size as u64),
        )
        .await
        .expect("push");
        assert_eq!(outcome.resumed_blocks, 0, "the old session resumes nothing");

        let requests = server.received_requests().await.expect("requests");
        let blocks: Vec<_> = requests
            .iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .collect();
        assert_eq!(blocks.len(), 2, "both blocks go up again");
        for block in &blocks {
            assert!(
                block
                    .url
                    .query_pairs()
                    .any(|(k, v)| k == "uploadid" && v == "U2"),
                "every block names the new id"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_unreadable_needed_list_keeps_a_proven_resume() {
        let server = MockServer::start().await;
        let size = (5 * MIB) as usize;
        // Same id, but the answer names no blocks at all: the drive said nothing about what it
        // holds, and a client that reads silence as "send it all over" turns every resume into a
        // re-upload. The manifest's own proof (digest matches the bytes on disk) still stands.
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP}),
            drive_lists("/big.bin", size as u64),
        )
        .await;
        let root = sandbox("silent");
        let local = root.join("big.bin");
        let bytes = make_file(&local, size);
        let uploads = root.join("uploads");
        let mtime = mtime_of(&local).expect("mtime");
        seed_manifest(
            &uploads,
            &local,
            "/big.bin",
            size as u64,
            mtime,
            UP,
            vec![(0, md5(&bytes[..BASE_BLOCK as usize]))],
        );

        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/big.bin", &uploads, &params, size as u64),
        )
        .await
        .expect("push");
        assert_eq!(
            outcome.resumed_blocks, 1,
            "silence does not contradict the proof"
        );
        let blocks = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .count();
        assert_eq!(blocks, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A flow whose only difference from the healthy one is what `filemetas` answers on the
    /// verification read.
    async fn push_with_listing(
        root: &Path,
        name: &str,
        target: &str,
        bytes: &[u8],
        filemetas: serde_json::Value,
    ) -> Result<Outcome> {
        let server = MockServer::start().await;
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP}),
            filemetas,
        )
        .await;
        let local = root.join(name);
        std::fs::write(&local, bytes).expect("write source");
        let uploads = root.join("uploads");
        let params = params();
        push(
            &wire(&server).await,
            item(&local, target, &uploads, &params, bytes.len() as u64),
        )
        .await
    }

    #[tokio::test]
    async fn the_length_the_drive_lists_is_the_gate() {
        let root = sandbox("gate");
        // Five bytes went up; the drive's own listing insists it holds six. That is a file that is
        // not ours, whatever the commit said — and the commit says nothing about length (it answers
        // `size: 0` even when the upload is perfect, live-confirmed), which is why this read is the
        // gate rather than the commit's echo.
        let error = push_with_listing(&root, "a.txt", "/a.txt", b"hello", drive_lists("/a.txt", 6))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("recorded 6 of 5 bytes"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_committed_file_the_drive_does_not_list_is_a_failure() {
        let root = sandbox("ghost");
        // The commit said yes, and the drive has never heard of the file. The upload did not
        // happen, and reporting it as one is the exact lie the "either complete or explained"
        // invariant forbids.
        let error = push_with_listing(
            &root,
            "a.txt",
            "/a.txt",
            b"hello",
            serde_json::json!({"errno": 12, "info": [{"errno": -9}]}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("listed no such file"), "{error}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_disagreeing_digest_is_reported_and_never_gates() {
        let root = sandbox("realdigest");
        // Live-confirmed the hard way: a clean 12 MiB three-block upload, commit `errno 0`, every
        // block digest agreeing block-by-block, came back from the listing with a recorded md5
        // that is not the md5 of the bytes we sent — for chunked files the recorded value
        // is the block-list creation record. Only the length gates; the digest is reported so
        // `--json` carries the whole picture, and a note must never be promoted to a verdict.
        let other = md5(b"not our bytes at all");
        let outcome = push_with_listing(
            &root,
            "a.txt",
            "/a.txt",
            b"hello",
            serde_json::json!({"errno": 0, "info": [{"path": "/a.txt", "isdir": 0, "size": 5, "md5": other}]}),
        )
        .await
        .expect("a complete upload with a disagreeing note");
        assert_eq!(outcome.md5.as_deref(), Some(other.as_str()));
        assert_eq!(outcome.md5_matched, Some(false));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::Unknown)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_renamed_commit_is_verified_where_the_bytes_actually_landed() {
        // The drive's answer to a collision is to keep both: the commit echoes the name it filed
        // under while the old occupant sits at the requested path. Verification must follow the
        // echo — reading the listing of the old occupant is how a renamed upload once looked
        // like a replacement that had not happened — and the report must say where it really went.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/2.0/pcs/file"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0, "servers": [{"server": server.uri()}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/precreate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errno": 0, "uploadid": UP})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/2.0/pcs/superfile2"))
            .respond_with(PerBlock)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/create"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0, "fs_id": 43, "size": 0, "path": "/a_20261113_134550.txt",
            })))
            .mount(&server)
            .await;
        // The listing answers for the name the drive chose; the old occupant at `/a.txt` is not
        // consulted at all.
        Mock::given(method("GET"))
            .and(path("/api/filemetas"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(drive_lists("/a_20261113_134550.txt", 5)),
            )
            .mount(&server)
            .await;

        let root = sandbox("renamed");
        let local = root.join("a.txt");
        std::fs::write(&local, b"hello").expect("write");
        let uploads = root.join("uploads");
        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/a.txt", &uploads, &params, 5),
        )
        .await
        .expect("the upload did land, just somewhere else");
        assert_eq!(outcome.target, "/a_20261113_134550.txt");
        assert!(outcome.renamed, "the report says the drive moved it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_garbled_digest_is_reported_and_never_required() {
        let root = sandbox("digest");
        // Verbatim from a live commit: 32 characters, and an `s` among them — the recorded "md5" is
        // not a digest of anything, so it gates nothing. It is still reported beside the one we
        // computed, because seeing it is how a mismatch becomes diagnosable from `--json` alone.
        let junk = "0a555ebe7s233e894f094690a7467aab";
        let outcome = push_with_listing(
            &root,
            "a.txt",
            "/a.txt",
            b"hello",
            serde_json::json!({"errno": 0, "info": [{"path": "/a.txt", "isdir": 0, "size": 5, "md5": junk}]}),
        )
        .await
        .expect("the upload itself succeeded");
        assert_eq!(outcome.md5.as_deref(), Some(junk));
        assert_eq!(outcome.md5_matched, Some(false));
        assert_eq!(
            outcome.md5_expected.as_deref(),
            Some(md5(b"hello").as_str())
        );
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::Unknown)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A single-block entry whose record is the content digest: the match is named, not just counted.
    #[tokio::test]
    async fn a_record_matching_the_content_is_named() {
        let root = sandbox("contentprov");
        let content = md5(b"hello");
        let outcome = push_with_listing(
            &root,
            "a.txt",
            "/a.txt",
            b"hello",
            serde_json::json!({"errno": 0, "info": [{"path": "/a.txt", "isdir": 0, "size": 5, "md5": content}]}),
        )
        .await
        .expect("a complete upload");
        assert_eq!(outcome.md5_matched, Some(true));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::Content)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The chunked creation record, named: the drive's md5 is the digest of the block list the
    /// commit sent. `PerBlock` answers each `partseq` with a synthetic digest and the commit
    /// re-presents those, so the prediction must be built from the submitted digests — not from the
    /// local bytes — which is exactly what this asserts.
    #[tokio::test]
    async fn a_chunked_record_matching_the_submitted_block_list_is_named() {
        let root = sandbox("blocklistprov");
        let block = BASE_BLOCK as usize;
        let bytes = vec![0xCDu8; block + 11];
        let d0 = "0".repeat(32);
        let d1 = format!("1{}", "0".repeat(31));
        let recorded = crate::digest::block_list_digest(&[d0.as_str(), d1.as_str()]);
        let size = bytes.len() as u64;
        let outcome = push_with_listing(
            &root,
            "big.bin",
            "/big.bin",
            &bytes,
            serde_json::json!({"errno": 0, "info": [{"path": "/big.bin", "isdir": 0, "size": size, "md5": recorded}]}),
        )
        .await
        .expect("a complete chunked upload");
        assert_eq!(outcome.md5_matched, Some(false));
        assert_eq!(
            outcome.md5_provenance,
            Some(crate::digest::Md5Provenance::BlockList)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn an_empty_file_uploads_as_one_empty_block() {
        let root = sandbox("empty");
        let server = MockServer::start().await;
        mount_flow(
            &server,
            serde_json::json!({"errno": 0, "uploadid": UP}),
            drive_lists("/zero.bin", 0),
        )
        .await;
        let local = root.join("zero.bin");
        let bytes = make_file(&local, 0);
        let uploads = root.join("uploads");
        let params = params();
        let outcome = push(
            &wire(&server).await,
            item(&local, "/zero.bin", &uploads, &params, 0),
        )
        .await
        .expect("an empty upload is still an upload");
        assert_eq!(outcome.bytes, 0);
        // The digest of nothing, from the same scan pass every other file gets.
        assert_eq!(
            outcome.md5_expected.as_deref(),
            Some("d41d8cd98f00b204e9800998ecf8427e")
        );
        assert!(bytes.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn a_block_refused_by_the_server_names_the_file_and_is_not_resent() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/2.0/pcs/file"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 0, "servers": [{"server": server.uri()}],
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/precreate"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"errno": 0, "uploadid": UP})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/2.0/pcs/superfile2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "errno": 4009, "error_msg": "bad block",
            })))
            .mount(&server)
            .await;

        let root = sandbox("refused");
        let local = root.join("big.bin");
        let size = (5 * MIB) as usize;
        make_file(&local, size);
        let uploads = root.join("uploads");
        let params = params();
        let error = push(
            &wire(&server).await,
            item(&local, "/big.bin", &uploads, &params, size as u64),
        )
        .await
        .unwrap_err();
        assert_eq!(error.kind(), "Server");
        assert!(
            error.to_string().contains("/big.bin"),
            "the file is named: {error}"
        );
        // An explained refusal is not retried: three copies of the same rejected block would only
        // cost the user their upload budget.
        let requests = server.received_requests().await.expect("requests");
        let attempts = requests
            .iter()
            .filter(|r| r.url.path() == "/rest/2.0/pcs/superfile2")
            .count();
        assert_eq!(attempts, 1, "a refusal is returned at once");
        // And nothing was filed: a refusal mid-block aborts before the commit, so the drive
        // holds no half file under this name.
        assert!(
            requests.iter().all(|r| r.url.path() != "/api/create"),
            "a refused upload must not commit"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn file_growing_mid_upload_errors_cleanly_instead_of_underflowing() {
        let root = sandbox("growing-file");
        let local = root.join("growing.bin");
        make_file(&local, 2048);
        let err = scan(&local, 1024, block_size(1024))
            .err()
            .expect("grown file must error");
        assert_eq!(err.kind(), "Storage");

        let shrunk = scan(&local, 4096, block_size(4096))
            .err()
            .expect("shrunk file must error");
        assert_eq!(shrunk.kind(), "Storage");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn incomplete_and_discard_handle_upload_manifests() {
        let root = sandbox("incomplete-discard");
        let state = root.join("state");
        let uploads = state.join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();

        // 1. Valid resumable manifest with block 0 (4 MiB) + trailing block 1 (1 MiB) landed out
        //    of 3 total blocks (9 MiB total), verifying trailing partial block byte math.
        let local_ok = root.join("ok.bin");
        let ok_size = 9 * MIB;
        make_file(&local_ok, ok_size as usize);
        let ok_mtime = mtime_of(&local_ok).unwrap();
        let mut ok_landed = BTreeMap::new();
        ok_landed.insert(0, "d0".to_string());
        ok_landed.insert(2, "d2".to_string());
        let ok_rec = ResumeRecord {
            local: local_ok.display().to_string(),
            target: "/up/ok.bin".to_string(),
            size: ok_size,
            mtime: ok_mtime,
            upload_id: "U-OK".to_string(),
            block_size: BASE_BLOCK,
            landed: ok_landed,
        };
        std::fs::write(
            uploads.join("aaaaaa111111.json"),
            serde_json::to_vec(&ok_rec).unwrap(),
        )
        .unwrap();

        // 2. Changed local file size -> WillRefetch.
        let local_changed = root.join("changed.bin");
        make_file(&local_changed, 1024);
        let changed_rec = ResumeRecord {
            local: local_changed.display().to_string(),
            target: "/up/changed.bin".to_string(),
            size: 2048,
            mtime: mtime_of(&local_changed).unwrap(),
            upload_id: "U-CHG".to_string(),
            block_size: BASE_BLOCK,
            landed: BTreeMap::new(),
        };
        std::fs::write(
            uploads.join("bbbbbb222222.json"),
            serde_json::to_vec(&changed_rec).unwrap(),
        )
        .unwrap();

        // 3. Missing local file -> Orphaned.
        let missing_rec = ResumeRecord {
            local: root.join("gone.bin").display().to_string(),
            target: "/up/gone.bin".to_string(),
            size: 512,
            mtime: 100,
            upload_id: "U-GONE".to_string(),
            block_size: BASE_BLOCK,
            landed: BTreeMap::new(),
        };
        std::fs::write(
            uploads.join("cccccc333333.json"),
            serde_json::to_vec(&missing_rec).unwrap(),
        )
        .unwrap();

        // 4. Corrupt manifest -> Unclaimed; `.json.tmp` -> ignored.
        std::fs::write(uploads.join("dddddd444444.json"), b"{not valid json").unwrap();
        std::fs::write(uploads.join("eeeee555555.json.tmp"), b"{}").unwrap();

        let jobs = super::incomplete(&state);
        assert_eq!(jobs.len(), 4);

        let by_key = |suffix: &str| {
            let full = format!("{KEY_PREFIX}{suffix}");
            jobs.iter().find(|j| j.key == full).cloned().unwrap()
        };

        let j_ok = by_key("aaaaaa111111");
        assert_eq!(j_ok.direction, crate::transfer::Direction::Upload);
        assert_eq!(j_ok.state, crate::transfer::State::Resumable);
        assert_eq!(j_ok.bytes_present, 5 * MIB);
        assert_eq!(j_ok.expected, Some(ok_size));
        assert_eq!(j_ok.local.as_deref(), Some(local_ok.as_path()));
        assert_eq!(
            j_ok.target.as_deref(),
            Some(std::path::Path::new("/up/ok.bin"))
        );

        let j_chg = by_key("bbbbbb222222");
        assert_eq!(j_chg.state, crate::transfer::State::WillRefetch);

        let j_gone = by_key("cccccc333333");
        assert_eq!(j_gone.state, crate::transfer::State::Orphaned);

        let j_bad = by_key("dddddd444444");
        assert_eq!(j_bad.state, crate::transfer::State::Unclaimed);
        assert!(j_bad.target.is_none());

        // Traversal keys rejected.
        assert!(super::discard(&state, "upload:../evil").is_err());
        assert!(super::discard(&state, "upload:..").is_err());
        assert!(super::discard(&state, "upload:").is_err());

        // Discard removes only the named manifest.
        super::discard(&state, "upload:aaaaaa111111").unwrap();
        assert!(!uploads.join("aaaaaa111111.json").exists());
        assert_eq!(super::incomplete(&state).len(), 3);

        let _ = std::fs::remove_dir_all(&root);
    }
}

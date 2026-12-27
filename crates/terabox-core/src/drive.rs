//! The drive tree walk: paginated listings turned into ready-to-fetch jobs.
//!
//! Separated from `share` deliberately. `share.rs` builds a nested preview tree it can print, bounded
//! by a request budget; this must hand out the leaves of a folder the user named, page by page, without
//! holding 10 000 entries — a download that silently skipped files would be a far worse surprise than
//! the hammering risk the share budget exists to bound.

use std::collections::VecDeque;

use futures::stream::{self, Stream, StreamExt};

use crate::ops::{Entry, Ops};

/// Default entries per listing request. `api/list` has no `has_more` and no total, so a page that is
/// exactly this long means "ask again" and a short one ends the directory.
const PAGE_SIZE: usize = 200;

/// Page size, overridable for testing.
///
/// `TERABOX_LIST_PAGE_SIZE` exists so offset paging is provable against the live server rather than
/// only against fixtures: a drive root with 2 entries cannot produce a second page at 200, but can at
/// 1. Precedent: `TERABOX_NO_KEYRING`, a documented hatch that keeps tests deterministic.
pub(crate) fn page_size() -> usize {
    std::env::var("TERABOX_LIST_PAGE_SIZE")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|size: &usize| *size > 0)
        .unwrap_or(PAGE_SIZE)
}

/// One file the walk found, with its link already resolved, so the puller never speaks to the API.
#[derive(Debug, Clone)]
pub struct Job {
    /// Drive path, e.g. `/stuff/raw/day1.jpg`.
    pub path: String,
    /// Path relative to the folder that was asked for, e.g. `raw/day1.jpg`. This is what the target
    /// tree is built from, so a nested folder is reproduced rather than flattened.
    pub relative: String,
    pub link: String,
    pub size: Option<u64>,
    pub md5: Option<String>,
}

/// What one page turned into. A page that failed, or a file the link batch refused to answer for, is
/// reported as a failure *of that path* rather than aborting the walk: one vanished file in a folder of
/// 500 must not cost the other 499.
#[derive(Debug, Clone)]
pub enum Found {
    Leaf(Job),
    /// A file already complete on disk, proved before any link was minted: a resumed pull
    /// reports it exactly like `transfer::pull`'s own already-complete early return, but
    /// without spending a link resolution on bytes nobody will fetch.
    Complete {
        path: String,
        relative: String,
        bytes: u64,
    },
    Failure {
        path: String,
        reason: String,
    },
}

/// A directory cursor: where to read next, how deep it is, and what its last page began with.
struct Cursor {
    dir: String,
    start: usize,
    depth: usize,
    /// First path of the previous page, to catch a server that ignores `start`.
    prev_first: Option<String>,
}

/// Walk `root` breadth-first, one page per poll, yielding leaves as they are discovered.
///
/// Laziness is the point: `unfold` produces a page only when the consumer asks, and the consumer
/// asks when a fetch slot frees, so backpressure needs no channel, no task, and no buffer of jobs.
/// `depth` bounds how far it descends (`None` = all the way).
pub fn walk<'a>(
    ops: &'a Ops,
    root: &'a str,
    depth: Option<usize>,
) -> impl Stream<Item = Found> + 'a {
    walk_into(ops, root, depth, None, false)
}

/// Walk `root` breadth-first, checking `local_root` (when given and `!force`) before spending
/// `api/filemetas` requests on files that already exist locally.
pub fn walk_into<'a>(
    ops: &'a Ops,
    root: &'a str,
    depth: Option<usize>,
    local_root: Option<&'a std::path::Path>,
    force: bool,
) -> impl Stream<Item = Found> + 'a {
    let queue = VecDeque::from([Cursor {
        dir: root.to_string(),
        start: 0,
        depth: 0,
        prev_first: None,
    }]);
    // `unfold`, not `try_unfold`: nothing here can fail the walk. A refused listing or an unanswered
    // file becomes a reported item, so there is no error type to carry alongside an infallible one.
    stream::unfold(queue, move |mut queue: VecDeque<Cursor>| async move {
        // The block returns `Option`, so `?` is the same early return, spelled shorter: no more pages
        // means the walk is finished.
        let cursor = queue.pop_front()?;
        let size = page_size();
        let (entries, error) = ops.list_page(&cursor.dir, cursor.start, size).await;
        // A directory that could not be read is named and then dropped, and this must be checked
        // before anything else: an unread folder returns no entries, and falling through would report
        // it as an empty one — the exact silence the project's listing invariant forbids.
        if !error.is_empty() {
            return Some((
                vec![Found::Failure {
                    path: cursor.dir,
                    reason: format!("could not be listed{error}"),
                }],
                queue,
            ));
        }
        if !entries.is_empty()
            && entries.first().map(|e| e.path.as_str()) == cursor.prev_first.as_deref()
        {
            // Same first entry as the previous page: `start` is being ignored, so continuing would
            // loop on page one forever. Say so instead of hanging.
            return Some((
                vec![Found::Failure {
                    path: cursor.dir,
                    reason: format!(
                        "listing made no progress past offset {} (the server ignored `start`)",
                        cursor.start
                    ),
                }],
                queue,
            ));
        }
        let last_page = entries.len() < size;
        let mut found = Vec::with_capacity(entries.len());
        let mut files = Vec::new();
        for entry in &entries {
            if entry.is_dir {
                if depth.is_none_or(|max| cursor.depth < max) {
                    queue.push_back(Cursor {
                        dir: entry.path.clone(),
                        start: 0,
                        depth: cursor.depth + 1,
                        prev_first: None,
                    });
                }
            } else {
                files.push(entry.clone());
            }
        }
        // Continue this directory before descending, so a wide folder's own files are not queued
        // behind the whole of its first child.
        if !last_page {
            queue.push_front(Cursor {
                dir: cursor.dir.clone(),
                start: cursor.start + entries.len(),
                depth: cursor.depth,
                prev_first: entries.first().map(|e| e.path.clone()),
            });
        }
        if !files.is_empty() {
            enum Slot {
                Ready(Found),
                NeedLink { path: String, relative: String },
            }
            let mut slots = Vec::with_capacity(files.len());
            let mut need_link = Vec::new();
            for file in &files {
                let Some(relative) = relative_to(root, &file.path) else {
                    slots.push(Slot::Ready(Found::Failure {
                        path: file.path.clone(),
                        reason: format!("refusing unsafe path from server: {}", file.path),
                    }));
                    continue;
                };
                // Only a regular file counts as already complete: a directory collision must still
                // reach `transfer::pull` so it is named as a storage error rather than skipped.
                if !force
                    && let Some(base) = local_root
                    && let Ok(target) = crate::ops::safe_join(base, &relative)
                    && let Ok(meta) = std::fs::metadata(&target)
                    && meta.is_file()
                {
                    slots.push(Slot::Ready(Found::Complete {
                        path: file.path.clone(),
                        relative,
                        bytes: meta.len(),
                    }));
                } else {
                    need_link.push(file.clone());
                    slots.push(Slot::NeedLink {
                        path: file.path.clone(),
                        relative,
                    });
                }
            }
            let links = if need_link.is_empty() {
                std::collections::HashMap::new()
            } else {
                ops.page_links(&need_link).await
            };
            for slot in slots {
                match slot {
                    Slot::Ready(item) => found.push(item),
                    Slot::NeedLink { path, relative } => match links.get(&path) {
                        Some(Ok(link)) if !link.dlink.is_empty() => found.push(Found::Leaf(Job {
                            path,
                            relative,
                            link: link.dlink.clone(),
                            size: link.size,
                            md5: link.md5.clone(),
                        })),
                        Some(Err(reason)) => found.push(Found::Failure {
                            path,
                            reason: reason.clone(),
                        }),
                        // A file the batch omitted (or returned with an empty dlink) is one named
                        // failure, not a hole in the tree: the server is free to answer a subset of
                        // the paths it was handed.
                        _ => found.push(Found::Failure {
                            path,
                            reason: "the link batch answered nothing for this file".to_string(),
                        }),
                    },
                }
            }
        }
        // `unfold`'s contract is `(item, next state)` — the order the compiler had to correct here.
        Some((found, queue))
    })
    .flat_map(stream::iter)
}

/// The path under the folder that was asked for. A root of `/` has no name to take away, so every
/// drive path simply loses its leading slash. Returns `None` if the resulting path contains unsafe
/// traversal segments (`.`, `..`, backslashes, NUL bytes, or empty).
pub(crate) fn relative_to(root: &str, path: &str) -> Option<String> {
    let rel = if root == "/" {
        path.trim_start_matches('/').to_string()
    } else {
        let root_trimmed = root.trim_end_matches('/');
        path.strip_prefix(root_trimmed)
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .map(|rest| rest.trim_start_matches('/'))
            .filter(|rest| !rest.is_empty())
            .unwrap_or_else(|| path.trim_start_matches('/'))
            .to_string()
    };
    if crate::ops::is_safe_relative(&rel) {
        Some(rel)
    } else {
        None
    }
}

/// A resolved link, as one entry of a `filemetas` batch answer.
#[derive(Debug, Clone, Default)]
pub struct Link {
    pub dlink: String,
    pub size: Option<u64>,
    pub md5: Option<String>,
}

impl Ops {
    /// One page of one directory. A failure comes back beside the entries rather than instead of
    /// them, so the walk can name the directory it could not read without losing the ones it could.
    /// The string is a formatted suffix (` (reason)`), empty when there is nothing to add.
    pub async fn list_page(&self, dir: &str, start: usize, size: usize) -> (Vec<Entry>, String) {
        let mut query = self.wire().endpoints.web_query();
        query.push(("dir", dir.to_string()));
        query.push(("order", "name".to_string()));
        query.push(("desc", "0".to_string()));
        query.push(("start", start.to_string()));
        query.push(("limit", size.to_string()));
        match self
            .wire()
            .get_json(self.wire().endpoints.list(), &query)
            .await
        {
            Ok(value) => {
                let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
                if errno != 0 {
                    let err = crate::ops::list_errno_error(dir, errno, &value);
                    return (Vec::new(), format!(" ({err})"));
                }
                (
                    value
                        .get("list")
                        .and_then(|v| v.as_array())
                        .map(|items| items.iter().filter_map(Entry::from_json).collect())
                        .unwrap_or_default(),
                    String::new(),
                )
            }
            Err(e) => (Vec::new(), format!(" ({e})")),
        }
    }

    /// Resolve every link in one page: `filemetas` takes a JSON array of paths, so a page costs
    /// a handful of requests rather than one per file — a handful rather than *one* because the
    /// target list rides in the URL and is bounded by both the 100-item backend cap (`errno 3` at
    /// 101) and the front end's ~8 KB URI limit (`414`, live-confirmed; [`crate::ops::path_batches`]
    /// enforces both). Keyed by the `path` the server echoes, never by position — a reordered or
    /// omitted answer then costs one named file, not the whole page — while collapsed `errno 12`
    /// batches are bisected so one missing file cannot hide its batch-mates, transient errors are
    /// retried, and batch-level refusals are propagated as per-file errors.
    async fn page_links(
        &self,
        files: &[Entry],
    ) -> std::collections::HashMap<String, std::result::Result<Link, String>> {
        let mut links = std::collections::HashMap::new();
        let mut work: VecDeque<Vec<usize>> = crate::ops::path_batches(files, |e| e.path.as_str())
            .into_iter()
            .collect();
        while let Some(batch) = work.pop_front() {
            let paths: Vec<&str> = batch.iter().map(|&i| files[i].path.as_str()).collect();
            let mut query = self.wire().endpoints.web_query();
            query.push(("target", serde_json::json!(paths).to_string()));
            query.push(("dlink", "1".to_string()));
            query.push(("origin", "dlna".to_string()));
            let mut attempt = 0usize;
            let answer = loop {
                match self
                    .wire()
                    .get_json(self.wire().endpoints.filemetas(), &query)
                    .await
                {
                    Err(e) if attempt < LINK_BATCH_RETRIES && retryable_batch_error(&e) => {
                        attempt += 1;
                        let unit =
                            (self.wire().page_pace() / 2).max(std::time::Duration::from_millis(5));
                        let wait = unit.saturating_mul(attempt as u32);
                        tracing::info!(
                            error = %e,
                            batch = batch.len(),
                            attempt,
                            after_ms = wait.as_millis() as u64,
                            "filemetas link batch failed transiently; retrying"
                        );
                        tokio::time::sleep(wait).await;
                    }
                    other => break other,
                }
            };
            match answer {
                Ok(value) => {
                    let top_errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
                    let Some(items) = value.get("info").and_then(|v| v.as_array()) else {
                        if top_errno == 12 && batch.len() > 1 {
                            let mid = batch.len() / 2;
                            let mut left = batch;
                            let right = left.split_off(mid);
                            tracing::info!(
                                batch = left.len() + right.len(),
                                "filemetas link batch collapsed with errno 12 and no info; bisecting"
                            );
                            work.push_front(right);
                            work.push_front(left);
                            continue;
                        }
                        tracing::warn!(
                            batch = batch.len(),
                            errno = top_errno,
                            "filemetas link batch answered no info"
                        );
                        let reason = if top_errno != 0 {
                            filemetas_errno_reason(top_errno, &value, true)
                        } else {
                            "link batch answered no info".to_string()
                        };
                        for &i in &batch {
                            links.insert(files[i].path.clone(), Err(reason.clone()));
                        }
                        continue;
                    };
                    let mut covered = std::collections::HashSet::with_capacity(items.len());
                    for item in items {
                        let Some(path) = crate::ops::text(item, &["path"]) else {
                            continue;
                        };
                        covered.insert(path.clone());
                        let item_errno = item.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
                        if item_errno != 0 {
                            links
                                .insert(path, Err(filemetas_errno_reason(item_errno, item, false)));
                            continue;
                        }
                        links.insert(
                            path,
                            Ok(Link {
                                dlink: crate::ops::text(item, &["dlink"]).unwrap_or_default(),
                                size: crate::ops::number_lenient(item, &["size"]),
                                md5: crate::ops::text(item, &["md5"]),
                            }),
                        );
                    }
                    let mut uncovered: Vec<usize> = batch
                        .iter()
                        .copied()
                        .filter(|&i| !covered.contains(&files[i].path))
                        .collect();
                    if top_errno == 12 && uncovered.len() > 1 {
                        let mid = uncovered.len() / 2;
                        let right = uncovered.split_off(mid);
                        tracing::info!(
                            batch = batch.len(),
                            unresolved = uncovered.len() + right.len(),
                            "filemetas batch collapsed with errno 12; bisecting"
                        );
                        work.push_front(right);
                        work.push_front(uncovered);
                        continue;
                    }
                    if top_errno != 0 && !uncovered.is_empty() {
                        let reason = if uncovered.len() == 1
                            && items.len() == 1
                            && crate::ops::text(&items[0], &["path"]).is_none()
                            && let Some(item_errno) = items[0]
                                .get("errno")
                                .and_then(|v| v.as_i64())
                                .filter(|&e| e != 0)
                        {
                            filemetas_errno_reason(item_errno, &items[0], false)
                        } else {
                            filemetas_errno_reason(top_errno, &value, true)
                        };
                        for i in uncovered {
                            links.insert(files[i].path.clone(), Err(reason.clone()));
                        }
                        tracing::warn!(
                            batch = batch.len(),
                            errno = top_errno,
                            returned = items.len(),
                            "filemetas link batch refused"
                        );
                    }
                }
                // A refused batch loses only its own files, each named downstream by the walk;
                // the reason is logged here so a systemic refusal is diagnosable and also carried
                // onto every file in the batch so the user sees why it failed.
                Err(e) => {
                    tracing::warn!(%e, batch = batch.len(), "filemetas link batch failed");
                    let reason = format!("link batch failed: {e}");
                    for &i in &batch {
                        links.insert(files[i].path.clone(), Err(reason.clone()));
                    }
                }
            }
        }
        links
    }
}

const LINK_BATCH_RETRIES: usize = 2;

fn retryable_batch_error(e: &crate::error::TeraBoxError) -> bool {
    match e {
        crate::error::TeraBoxError::Network(_) | crate::error::TeraBoxError::Stalled { .. } => true,
        crate::error::TeraBoxError::HttpStatus { status, .. } => {
            matches!(status, 408 | 425 | 429 | 500..=599)
        }
        _ => false,
    }
}

fn filemetas_errno_reason(errno: i64, value: &serde_json::Value, batch_level: bool) -> String {
    match errno {
        -6 => crate::error::TeraBoxError::AuthExpired.to_string(),
        -9 => crate::error::TeraBoxError::FileGone.to_string(),
        _ => {
            let prefix = if batch_level {
                "link batch refused"
            } else {
                "filemetas refused this file"
            };
            match crate::ops::text(value, &["errmsg", "error_msg", "show_msg", "message"])
                .filter(|m| !m.is_empty())
            {
                Some(msg) => format!("{prefix} (errno {errno}: {msg})"),
                None => format!("{prefix} (errno {errno})"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::relative_to;

    #[test]
    fn a_job_is_named_relative_to_the_folder_asked_for() {
        assert_eq!(
            relative_to("/stuff", "/stuff/notes.txt").as_deref(),
            Some("notes.txt")
        );
        assert_eq!(
            relative_to("/stuff", "/stuff/raw/day1.jpg").as_deref(),
            Some("raw/day1.jpg")
        );
        // The root has no name to strip, so paths simply lose their leading slash.
        assert_eq!(relative_to("/", "/a/b.pdf").as_deref(), Some("a/b.pdf"));
        // A name equal to the folder must not become an empty relative path.
        assert_eq!(relative_to("/stuff", "/stuff").as_deref(), Some("stuff"));
        // Stripping must respect segment boundaries so `/stu` doesn't corrupt `/stuff/a.txt`.
        assert_eq!(
            relative_to("/stu", "/stuff/a.txt").as_deref(),
            Some("stuff/a.txt")
        );
    }

    #[test]
    fn relative_to_rejects_traversal() {
        assert_eq!(relative_to("/stuff", "/stuff/../../etc/passwd"), None);
        assert_eq!(relative_to("/", "/../secret"), None);
        assert_eq!(relative_to("/stuff", "/stuff/a\\b"), None);
    }
}

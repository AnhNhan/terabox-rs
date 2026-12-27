use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::stream::StreamExt;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::progress::{self, Event, Reporter};

/// How a `put` behaves. The mirror of [`Fetch`], carrying the flags a push needs and dropping the one
/// it does not: there is no `pre_count`, because the tree being uploaded is local, so its exact
/// totals are free — a `get` has to spend listings to learn them.
#[derive(Debug, Clone)]
pub struct Put {
    /// Drive folder to write into. `None` is the drive root: the documented default rather than a
    /// location inferred from the account.
    pub to: Option<String>,
    /// Replace a file the destination already holds.
    pub force: bool,
    /// Send a directory's contents. A directory source without this is refused.
    pub recursive: bool,
    /// Files in flight at once. Bounds concurrent uploads rather than queued files, so a tree of
    /// thousands cannot become thousands of open connections.
    pub concurrency: usize,
}

impl Default for Put {
    fn default() -> Self {
        Self {
            to: None,
            force: false,
            recursive: false,
            concurrency: DEFAULT_CONCURRENCY,
        }
    }
}

/// What one `put` delivered: every file now in the drive, and every local path it could not place.
#[derive(Debug, Clone, Serialize)]
pub struct PutReport {
    /// The drive folder written into, normalised to a leading slash.
    pub dir: String,
    /// File or folder. Unlike [`Report`], which learns this from the server, a push reads it off the
    /// local filesystem: the source was on this machine, so there is nothing to ask.
    pub kind: Kind,
    pub files: Vec<crate::upload::Outcome>,
    /// Targets the drive already held — same name, same length — so this run sent nothing for
    /// them. A re-run of a killed upload lands its finished files here, not in `failures`: the
    /// resume reports the work that is left, not the work that is done. Length is the whole gate,
    /// the same one the download side lives with, because this service's recorded digest does not
    /// describe the bytes (see [`crate::upload`]).
    pub skipped: Vec<String>,
    pub failures: Vec<Failure>,
}

impl PutReport {
    /// True when nothing went wrong, for the same reason [`Report::complete`] exists.
    pub fn complete(&self) -> bool {
        self.failures.is_empty()
    }
}

/// One local file and the drive path it is destined for.
#[derive(Debug, Clone)]
pub(super) struct PutJob {
    pub(super) local: std::path::PathBuf,
    pub(super) target: String,
    pub(super) size: u64,
}

/// What the local arguments turned into.
pub(super) struct PutPlan {
    pub(super) jobs: Vec<PutJob>,
    /// Drive folders that have to exist before anything can be written into them, shallowest first.
    pub(super) folders: Vec<String>,
    pub(super) failures: Vec<Failure>,
    /// Whether the report describes a folder's worth of files.
    pub(super) folder: bool,
}

/// A push's outcome inside the concurrent stream, where one failure must become an item rather than
/// ending the stream.
enum PutPulled {
    Done(crate::upload::Outcome),
    Failed(Failure),
    /// The push was stopped by the run's token — the mirror of [`Pulled::Cancelled`], and kept
    /// apart from `Failed` for the same reason: a cancelled transfer is not a failed one.
    Cancelled,
}

/// Turn the local arguments into `(file, drive path)` pairs, the drive folders they need, and the
/// problems found on the way.
///
/// Pure against the filesystem rather than the network, so the tree rules are testable without a
/// server. A directory source becomes a directory *of its own* under the destination — the rule a
/// folder pull uses in reverse — so `put ./photos --to /docs -r` lands `/docs/photos/…` rather than
/// scattering a thousand loose files into `/docs`.
///
/// Symlinks are refused, never followed: inside a tree a link back to an ancestor is an endless walk,
/// and silently skipping one would be a tree that uploaded less than it said it did.
pub(super) fn plan_put(sources: &[std::path::PathBuf], put: &Put, dir: &str) -> Result<PutPlan> {
    let mut jobs = Vec::new();
    let mut folders = Vec::new();
    let mut failures = Vec::new();
    let mut folder = sources.len() > 1;

    for source in sources {
        let meta = std::fs::symlink_metadata(source)
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", source.display())))?;
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .ok_or_else(|| TeraBoxError::Internal(format!("{} names no file", source.display())))?;
        if meta.file_type().is_symlink() {
            failures.push(Failure {
                path: source.display().to_string(),
                reason: "a symlink, and the client does not follow symlinks".to_string(),
            });
            continue;
        }
        if meta.is_dir() {
            if !put.recursive {
                return Err(TeraBoxError::NeedsRecursive(source.display().to_string()));
            }
            folder = true;
            let prefix = drive_join(dir, &name);
            folders.push(prefix.clone());
            let mut stack = vec![(source.clone(), String::new())];
            while let Some((path, relative)) = stack.pop() {
                let read = match std::fs::read_dir(&path) {
                    Ok(read) => read,
                    Err(e) => {
                        // One unreadable folder is named and dropped rather than ending the walk: the
                        // files it holds are lost, and the run says which.
                        failures.push(Failure {
                            path: path.display().to_string(),
                            reason: format!("could not be read: {e}"),
                        });
                        continue;
                    }
                };
                for entry in read.flatten() {
                    let child = entry.path();
                    let child_name = entry.file_name().to_string_lossy().to_string();
                    let child_rel = if relative.is_empty() {
                        child_name.clone()
                    } else {
                        format!("{relative}/{child_name}")
                    };
                    let target = format!("{prefix}/{child_rel}");
                    let Ok(child_meta) = std::fs::symlink_metadata(&child) else {
                        failures.push(Failure {
                            path: child.display().to_string(),
                            reason: "no metadata; it may have vanished".to_string(),
                        });
                        continue;
                    };
                    if child_meta.file_type().is_symlink() {
                        failures.push(Failure {
                            path: child.display().to_string(),
                            reason: "a symlink, and the client does not follow symlinks"
                                .to_string(),
                        });
                        continue;
                    }
                    if child_meta.is_dir() {
                        folders.push(target);
                        stack.push((child, child_rel));
                    } else if child_meta.is_file() {
                        jobs.push(PutJob {
                            local: child,
                            target,
                            size: child_meta.len(),
                        });
                    } else {
                        failures.push(Failure {
                            path: child.display().to_string(),
                            reason: "not a regular file".to_string(),
                        });
                    }
                }
            }
            continue;
        }
        if meta.is_file() {
            jobs.push(PutJob {
                local: source.clone(),
                target: drive_join(dir, &name),
                size: meta.len(),
            });
        } else {
            failures.push(Failure {
                path: source.display().to_string(),
                reason: "not a regular file".to_string(),
            });
        }
    }

    // Shallowest first, so a folder is never asked for beneath a parent that does not exist yet.
    // Ordered by segment count rather than by string: `/a-b` is shallower than `/a/b`.
    folders.sort_by_key(|path| path.split('/').count());
    folders.dedup();
    Ok(PutPlan {
        jobs,
        folders,
        failures,
        folder,
    })
}

impl Ops {
    /// Send local files into the drive.
    pub async fn put(
        &self,
        account: Option<&str>,
        sources: &[std::path::PathBuf],
        put: &Put,
    ) -> Result<PutReport> {
        // A fresh token nobody cancels: the convenience wrapper is a run with no stop signal.
        self.put_with_progress(
            account,
            sources,
            put,
            &progress::silent(),
            &CancellationToken::new(),
        )
        .await
    }

    /// `put`, with the live event stream handed to `report`.
    ///
    /// `cancel` is the run's stop signal — run identity, not request semantics, for the reason
    /// [`crate::transfer::Item::cancel`] gives. A stopped run answers [`TeraBoxError::Cancelled`];
    /// the blocks the drive already holds stay held, and a re-run resumes from them.
    pub async fn put_with_progress(
        &self,
        account: Option<&str>,
        sources: &[std::path::PathBuf],
        put: &Put,
        report: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<PutReport> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        self.put_as(&account, sources, put, report, cancel).await
    }

    /// The drive push for an account already resolved and seeded, for the reason `get_as` gives:
    /// resolving twice inside one command would let it act as two accounts if the active profile
    /// changed underneath it.
    pub(super) async fn put_as(
        &self,
        account: &ActiveAccount,
        sources: &[std::path::PathBuf],
        put: &Put,
        report: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<PutReport> {
        // A run stopped before it started owes no quota ask, no mkdir, no collision probe — the
        // same nothing the engine's own pre-cancel check keeps for a single push.
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        // Which rows `Started` opened and no retirement closed, so a cancel can retire exactly
        // those. Wrapped before the first event: every face below sees the same stream.
        let opened = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let tracked = track_open_rows(report.clone(), Arc::clone(&opened));
        let report = &tracked;
        // The destination is a drive path, so it gets the normalisation every other path gets. An
        // omitted `--to` is the root by definition, and the output names it, so the default is never
        // a silent one.
        let dir = match put.to.as_deref() {
            Some(explicit) => drive_path(explicit),
            None => "/".to_string(),
        };
        let dir = dir.trim_end_matches('/').to_string();
        let dir = if dir.is_empty() { "/".to_string() } else { dir };

        let PutPlan {
            jobs: planned,
            folders,
            failures,
            folder,
        } = plan_put(sources, put, &dir)?;
        let mut failures = failures;
        let kind = if folder { Kind::Folder } else { Kind::File };
        report(Event::Kind {
            folder,
            path: dir.clone(),
        });
        if folder {
            // Exact totals before a byte moves, because a push knows its own tree.
            report(Event::Planned {
                files: planned.len(),
                bytes: planned.iter().map(|job| job.size).sum(),
            });
        }
        let bytes: u64 = planned.iter().map(|job| job.size).sum();

        if planned.is_empty() && folders.is_empty() {
            // Nothing to send and nowhere new to make: hand back what was found rather than an empty
            // success that reads like a bug.
            return Ok(PutReport {
                dir,
                kind,
                files: Vec::new(),
                skipped: Vec::new(),
                failures,
            });
        }

        // Space first: a 10 GB push into a full drive should fail before it has created folders in
        // it. An unreadable quota is not a refusal, and the server's own answer is the backstop.
        if bytes > 0
            && let Ok((Some(used), Some(total))) = self.quota_report().await
            && total.saturating_sub(used) < bytes
        {
            return Err(TeraBoxError::QuotaExceeded);
        }

        // The destination has to exist before a byte is sent: a missing folder answers a bare
        // `errno 2` on the save route, and an upload that learned it only at commit would have paid
        // for every block twice.
        let params = self.write_params(account).await;
        if dir != "/" && self.drive_is_file(&dir).await? {
            return Err(TeraBoxError::TargetExists(format!("{dir} is a file")));
        }
        // The folder that was named is created too, not only the ones the tree implies. A single
        // file pushed at a destination nobody has made yet has nothing in `folders` to create it,
        // and would otherwise fail at the point the server says so rather than the point we could
        // have quietly fixed it.
        let mut wanted = Vec::with_capacity(folders.len() + 1);
        if dir != "/" {
            wanted.push(dir.clone());
        }
        wanted.extend(folders.iter().cloned());
        self.ensure_drive_dirs(&wanted, &account.devuid).await?;

        // Collisions are settled before anything moves, so a refused upload costs no bytes. With
        // `--force` there is nothing to settle: the replace is the server's decision at commit.
        // The probe answers with lengths too, because a target the drive holds byte-for-byte is not
        // a collision to refuse — it is a file this run has already delivered, which is what makes
        // a re-run of a killed push finish the job instead of re-litigating it.
        let staged = if put.force || planned.is_empty() {
            Default::default()
        } else {
            let paths: Vec<String> = planned.iter().map(|job| job.target.clone()).collect();
            self.staged_listing(&paths).await?
        };
        let asked = planned.len();
        let mut jobs = Vec::with_capacity(asked);
        let mut skipped = Vec::new();
        for job in planned {
            if !put.force
                && let Some((size, is_dir)) = staged.get(&job.target)
            {
                if !is_dir && *size == Some(job.size) {
                    // Identical name and length: the resume's answer, not a refusal. Re-uploading
                    // could only duplicate — this service has no in-place replace, and `--force`
                    // proves it by watching the drive rename the arrival.
                    report(Event::Skipped {
                        path: job.target.clone(),
                        bytes: job.size,
                    });
                    skipped.push(job.target);
                    continue;
                }
                // One file asked for and refused is the whole command's answer, so it is a typed
                // error a script can branch on. In a folder it is one row among many: naming the
                // collision must not cost the files that did not collide.
                if asked == 1 {
                    return Err(TeraBoxError::TargetExists(job.target));
                }
                report(Event::Failed {
                    id: None,
                    path: job.target.clone(),
                    reason:
                        "already in the drive with different bytes; pass --force to upload anyway"
                            .to_string(),
                });
                failures.push(Failure {
                    path: job.target,
                    reason:
                        "already in the drive with different bytes; pass --force to upload anyway"
                            .to_string(),
                });
                continue;
            }
            jobs.push(job);
        }
        let ondup = if put.force {
            crate::upload::Ondup::Overwrite
        } else {
            crate::upload::Ondup::Newcopy
        };

        let wire = self.wire();
        let uploads = self.paths.state_dir.join("uploads");
        let state_dir: &Path = &uploads;
        let params_ref: &[(&'static str, String)] = &params;
        let _budget = self.transfer_pool.register_op(put.concurrency.max(1));
        let pool = &self.transfer_pool;
        let next_id = &AtomicU64::new(1);
        let pushes = futures::stream::iter(jobs).map(move |job| {
            let report = report.clone();
            async move {
                let _permit = match pool.acquire(cancel).await {
                    Ok(permit) => permit,
                    Err(_) => return PutPulled::Cancelled,
                };
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                let outcome = crate::upload::push(
                    wire,
                    crate::upload::Item {
                        local: &job.local,
                        target: &job.target,
                        state_dir,
                        size: job.size,
                        ondup,
                        params: params_ref,
                        progress: Some(crate::progress::Progress {
                            report: report.clone(),
                            id,
                        }),
                        cancel,
                    },
                )
                .await;
                match outcome {
                    Ok(outcome) => {
                        report(Event::Uploaded {
                            id,
                            outcome: outcome.clone(),
                        });
                        PutPulled::Done(outcome)
                    }
                    Err(TeraBoxError::Cancelled) => {
                        // A stopped push is not a failed one: no `Failed` line may blame the
                        // service for the user's choice. The drain retires the row this push
                        // opened as cancelled, with every other row still open.
                        PutPulled::Cancelled
                    }
                    Err(e) => {
                        // The id travels even though the push failed: `Started` may have fired before
                        // a block broke mid-upload, and a row that was opened has to be retired.
                        report(Event::Failed {
                            id: Some(id),
                            path: job.target.clone(),
                            reason: e.to_string(),
                        });
                        PutPulled::Failed(Failure {
                            path: job.target,
                            reason: e.to_string(),
                        })
                    }
                }
            }
        });
        let mut files = Vec::new();
        // `max(1)`: `buffer_unordered(0)` panics, and a `--concurrency 0` from a script should mean
        // "slowest", not "crash". The drain lives in a block of its own so a cancel drops the
        // pinned stream — and every in-flight push future with it — before the retirement events
        // are emitted.
        let stopped = {
            let pushes = pushes.buffer_unordered(put.concurrency.max(1));
            futures::pin_mut!(pushes);
            let mut stopped = false;
            while !stopped {
                // `biased`: a stop already asked for must not race one more item through — the
                // token is checked before the stream is advanced again.
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { stopped = true; None }
                    item = pushes.next() => item,
                };
                let Some(item) = next else { break };
                match item {
                    PutPulled::Done(outcome) => files.push(outcome),
                    PutPulled::Failed(failure) => failures.push(failure),
                    PutPulled::Cancelled => stopped = true,
                }
            }
            stopped
        };
        if stopped {
            // No `Done`: the totals were never finalized, and a renderer told the walk ended would
            // compute an ETA for a run that is not happening. Files the drive already committed
            // stay committed; the uniform answer for the run is the typed cancel.
            retire_open_rows(report, &opened);
            return Err(TeraBoxError::Cancelled);
        }
        // After the last push, not before: a renderer computing an ETA needs both that no more files
        // will appear and that nothing is still in flight.
        report(Event::Done);
        // A push changed the folder it wrote into, and — with `-r` — every folder it made on the
        // way down. Each one's listing is now missing the row this run delivered.
        let mut folders = vec![dir.clone()];
        folders.extend(files.iter().map(|f| crate::upload::parent_of(&f.target)));
        self.invalidate_write(&account.name, &folders, &[]);
        Ok(PutReport {
            dir,
            kind,
            files,
            skipped,
            failures,
        })
    }

    /// The params every drive write carries: the desktop dressing that opens its gate, plus the
    /// `app_id` the PCS endpoints name the client by.
    ///
    /// Deliberately *not* `web_query()`: the two sets disagree on `channel` and `clienttype`, and
    /// sending both would put two values for each key in one query.
    pub(super) async fn write_params(
        &self,
        account: &ActiveAccount,
    ) -> Vec<(&'static str, String)> {
        let mut params = self
            .wire()
            .endpoints
            .desktop_query(&account.devuid, self.vip_param().await);
        params.push(("app_id", crate::wire::endpoints::APP_ID.to_string()));
        params
    }

    /// Whether a drive path is held by a file rather than a folder. A missing path is not a file, and
    /// an answer that describes some *other* path is not an answer about this one either — `filemetas`
    /// echoes a `path`, and trusting a mismatched entry would report a folder as a file.
    pub(super) async fn drive_is_file(&self, path: &str) -> Result<bool> {
        let mut query = self.wire().endpoints.web_query();
        query.push(("target", serde_json::json!([path]).to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.filemetas(), &query)
            .await?;
        let Some(entry) = value
            .get("info")
            .and_then(|v| v.as_array())
            .and_then(|items| items.first())
        else {
            return Ok(false);
        };
        if entry.get("errno").and_then(|v| v.as_i64()) == Some(-9) {
            return Ok(false);
        }
        if let Some(seen) = text(entry, &["path"])
            && seen != path
        {
            return Ok(false);
        }
        Ok(number_lenient(entry, &["isdir"]).is_none_or(|flag| flag == 0))
    }
}

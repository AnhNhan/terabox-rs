use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::stream::StreamExt;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::drive;
use crate::progress::{self, Event, Reporter};

impl Ops {
    /// Fetch one drive file: ask for its link, then hand the link to `transfer` and stay out of the
    /// way. Nothing here mentions `.part` files, ranges, or checksums — that is the engine's contract
    /// — and the CLI binds no logic either, so `--json` and MCP get identical behaviour.
    ///
    /// `to` wins over the configured target dir, which wins over the working directory. The output
    /// name is the drive's own, so a re-run finds the same file and the one-output-per-source
    /// invariant holds by construction rather than by luck.
    pub async fn get(&self, account: Option<&str>, path: &str, fetch: &Fetch) -> Result<Report> {
        // A fresh token nobody cancels: the convenience wrapper is a run with no stop signal.
        self.get_with_progress(
            account,
            path,
            fetch,
            &progress::silent(),
            &CancellationToken::new(),
        )
        .await
    }

    /// `get`, with the live event stream handed to `report`.
    ///
    /// `cancel` is the run's stop signal — run identity, not request semantics, for the reason
    /// [`crate::transfer::Item::cancel`] gives. A stopped run answers [`TeraBoxError::Cancelled`];
    /// the `.part` and manifest are kept exactly as a killed run leaves them, resumable.
    pub async fn get_with_progress(
        &self,
        account: Option<&str>,
        path: &str,
        fetch: &Fetch,
        report: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        self.get_as(&account, path, fetch, report, cancel, None)
            .await
    }

    /// The drive pull for an account already resolved and seeded. Separate from
    /// `get_with_progress` because the share fallback re-enters it for a staged path: resolving a
    /// second time would let one command act as two accounts if the active profile changed beneath it.
    pub(super) async fn get_as(
        &self,
        account: &ActiveAccount,
        path: &str,
        fetch: &Fetch,
        report: &Reporter,
        cancel: &CancellationToken,
        origin: Option<&crate::transfer::SourceSpec>,
    ) -> Result<Report> {
        // A run stopped before it started owes no `filemetas` ask — the same nothing the engine's
        // own pre-cancel check keeps for the pull itself. The share fallback re-enters here per
        // root, so this also stops a staged pull between roots without a second request.
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let dir = drive_path(path);

        let mut query = self.wire().endpoints.web_query();
        // The API takes a JSON array of paths, so the quoting is built by the serializer rather than
        // by hand: a drive name with a quote or a backslash in it must not break the argument.
        query.push(("target", serde_json::json!([dir]).to_string()));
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
        // A 200 can still carry a refusal, and the wire mapper keys on message text this payload has
        // none of. A path that does not exist answers `{"errno":12,"info":[{"errno":-9}]}`, so the
        // per-item errno is read here rather than letting a refusal surface as "no download link" —
        // which would send the user hunting for a broken endpoint when the real answer is that the
        // file is not there. Unmapped codes keep their number so drift stays visible.
        let item_errno = info.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        if item_errno != 0 || errno != 0 {
            return Err(if item_errno == -9 {
                TeraBoxError::FileGone
            } else {
                TeraBoxError::Server {
                    errno: if item_errno != 0 { item_errno } else { errno },
                    message: text(&value, &["error_msg", "msg", "message"])
                        .unwrap_or_else(|| format!("{dir}: no download link")),
                }
            });
        }
        let link = info
            .get("dlink")
            .and_then(|v| v.as_str())
            .filter(|link| !link.is_empty())
            .unwrap_or("")
            .to_string();
        if link.is_empty() {
            // Not a broken endpoint: `filemetas` answers a directory with `isdir:1`, `size:0` and no
            // `dlink` at all (live-confirmed on `/stuff`), so a missing link here means the source was
            // a folder. Tested before the link is required because the refusal depends on which flags
            // the caller passed, not on what the server left out.
            if number_lenient(info, &["isdir"]).is_some_and(|n| n != 0) {
                if let Some(guard) = folder_guard(&dir, fetch) {
                    return Err(guard);
                }
                report(Event::Kind {
                    folder: true,
                    path: dir.clone(),
                });
                return self
                    .get_folder(account, &dir, fetch, report, cancel, origin)
                    .await;
            }
            return Err(TeraBoxError::Internal(format!(
                "{dir} answered with no download link"
            )));
        }
        let size = number_lenient(info, &["size"]);
        let md5 = text(info, &["md5"]);

        // The output name is derived only for a file, and after the directory check: the root path has
        // no last segment to name, and `get /` is a folder question, not a missing-name one.
        let name = basename(&dir)
            .ok_or_else(|| TeraBoxError::Internal(format!("{path} names no file")))?;
        let base = self.target_base(fetch, account)?;
        let target = safe_join(&base, name)?;

        // The manifest's memory of this run: the caller's origin when there is one (a share pull
        // re-entering for a staged path keeps the ORIGINAL link), else the drive path itself.
        let source = origin
            .cloned()
            .unwrap_or_else(|| crate::transfer::SourceSpec {
                kind: crate::transfer::SourceKind::Drive,
                path: dir.clone(),
                recursive: false,
                account: account.email.clone(),
            });

        report(Event::Kind {
            folder: false,
            path: dir.clone(),
        });
        report(Event::Destination { dir: base });
        let _budget = self.transfer_pool.register_op(fetch.concurrency.max(1));
        let _permit = self.transfer_pool.acquire(cancel).await?;
        let mut outcome = crate::transfer::pull(
            self.wire(),
            crate::transfer::Item {
                dlink: &link,
                target: &target,
                state_dir: &self.paths.state_dir,
                size,
                md5: md5.as_deref(),
                force: fetch.force,
                spans: fetch.spans,
                progress: Some(crate::transfer::Progress {
                    report: report.clone(),
                    id: 1,
                }),
                cancel,
                source: Some(source.clone()),
            },
        )
        .await;
        if let Err(e) = &outcome
            && retryable_link_error(e)
        {
            // Transport-level failure: re-mint the link once and retry, resuming from the
            // `.part` — a sick CDN edge heals with a fresh link (live-confirmed).
            match self.drive_dlink(&dir).await {
                Ok(fresh) => {
                    tracing::info!(path = %dir, "re-minted the download link after a transport failure; retrying");
                    outcome = crate::transfer::pull(
                        self.wire(),
                        crate::transfer::Item {
                            dlink: &fresh,
                            target: &target,
                            state_dir: &self.paths.state_dir,
                            size,
                            md5: md5.as_deref(),
                            force: fetch.force,
                            spans: fetch.spans,
                            progress: Some(crate::transfer::Progress {
                                report: report.clone(),
                                id: 1,
                            }),
                            cancel,
                            source: Some(source.clone()),
                        },
                    )
                    .await;
                }
                Err(re) => {
                    tracing::warn!(error = %re, path = %dir, "could not re-mint the download link");
                }
            }
        }
        let outcome = outcome?;
        report(Event::Fetched {
            id: 1,
            outcome: outcome.clone(),
        });
        Ok(Report {
            path: dir,
            kind: Kind::File,
            files: vec![outcome],
            failures: Vec::new(),
            // A single file is never measured against itself: the expectation is what a *line* can
            // deliver, and one stream is the only thing this run will ever show.
            notices: Vec::new(),
        })
    }

    /// Fetch every file beneath a folder, with the tree preserved under the target.
    ///
    /// Sequential for now. One failure never stops the walk: a 500-file folder with one vanished file
    /// must still deliver 499, so each problem is named with the path it happened to and reported
    /// beside the files that did arrive.
    pub(super) async fn get_folder(
        &self,
        account: &ActiveAccount,
        dir: &str,
        fetch: &Fetch,
        report: &Reporter,
        cancel: &CancellationToken,
        origin: Option<&crate::transfer::SourceSpec>,
    ) -> Result<Report> {
        let base = self.target_base(fetch, account)?;
        // A named folder gets a directory of its own, so a pull into ~/Downloads cannot scatter a
        // thousand loose files among the user's own. The root has no name to take, and reaching it
        // takes `--allow-root`, so drive paths land under the target as written.
        let root = match basename(dir) {
            Some(name) if dir != "/" => safe_join(&base, name)?,
            _ => base,
        };
        // Created up front so an empty folder still produces the directory the user named, rather than
        // a silent nothing that looks like a failed pull.
        std::fs::create_dir_all(&root)
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", root.display())))?;
        report(Event::Destination { dir: root.clone() });
        // Transport failures re-mint through the same `filemetas` call the walk resolved with.
        let relink = Relink::Drive { ops: self };
        let source = origin
            .cloned()
            .unwrap_or_else(|| crate::transfer::SourceSpec {
                kind: crate::transfer::SourceKind::Drive,
                path: dir.to_string(),
                recursive: true,
                account: account.email.clone(),
            });

        if fetch.pre_count {
            // Exact totals before a byte moves, at the cost of holding the whole job list: the walk is
            // drained to a Vec, its sizes summed into `Planned`, and only then does pulling start. A
            // 10 000-item tree pays for that in listings first and memory second, which is why this is
            // opt-in rather than the default.
            let jobs = {
                let found = drive::walk_into(self, dir, fetch.depth, Some(&root), fetch.force);
                futures::pin_mut!(found);
                found.collect::<Vec<_>>().await
            };
            let files = jobs
                .iter()
                .filter(|found| {
                    matches!(found, drive::Found::Leaf(_) | drive::Found::Complete { .. })
                })
                .count();
            let bytes = jobs.iter().fold(0u64, |sum, found| match found {
                // A job the drive gave no size for counts as zero: the total is then honest about what
                // is known rather than padded with a guess. An already-complete file counts its bytes
                // on disk, which are exactly the bytes it will not re-fetch.
                drive::Found::Leaf(job) => sum + job.size.unwrap_or(0),
                drive::Found::Complete { bytes, .. } => sum + bytes,
                drive::Found::Failure { .. } => sum,
            });
            report(Event::Planned { files, bytes });
            self.pull_all(
                futures::stream::iter(jobs),
                dir,
                &root,
                fetch,
                report,
                Some(&relink),
                cancel,
                &source,
            )
            .await
        } else {
            let found = drive::walk_into(self, dir, fetch.depth, Some(&root), fetch.force);
            futures::pin_mut!(found);
            self.pull_all(
                found,
                dir,
                &root,
                fetch,
                report,
                Some(&relink),
                cancel,
                &source,
            )
            .await
        }
    }

    /// Pull every job the stream yields, under one concurrency budget, and assemble the report.
    ///
    /// Concurrency caps in-flight pulls rather than fanning out over a collected list: the stream is
    /// only advanced when a slot frees, so listing, link resolution and fetching stay coupled by
    /// backpressure and memory holds one page plus `concurrency` transfers. Being advanced only on
    /// demand makes the *producer* responsible for running ahead of it — see *Intake never sets the
    /// ceiling* in architecture.md.
    ///
    /// `relink` is the route's way to mint a fresh link for a job whose pull failed at the
    /// transport level (see [`retryable_link_error`]): each such job is retried exactly once,
    /// resuming from its `.part` — a sick CDN edge heals with a newly minted link, live-confirmed.
    // `cancel` joins the route's hand-me-downs for the reason `save_share_tree` gives: a struct to
    // carry them would only rename the same arguments.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn pull_all<'r, S>(
        &self,
        mut jobs: S,
        dir: &str,
        root: &Path,
        fetch: &Fetch,
        report: &Reporter,
        relink: Option<&Relink<'r>>,
        cancel: &CancellationToken,
        source: &crate::transfer::SourceSpec,
    ) -> Result<Report>
    where
        S: futures::stream::Stream<Item = drive::Found> + Unpin,
    {
        let wire = self.wire();

        // The run's throughput expectation is measured rather than quoted: advance the stream to the
        // first file that will actually move, time one bounded range of it, then hand the peeked
        // items back untouched. The peek is bounded because a fully resumed tree is nothing but
        // `Complete` rows, and draining it in search of a leaf would hold the whole job list in
        // memory — the one thing the bounded walk exists to avoid. No leaf inside the window means no
        // expectation, which means no notice: silence, never a guess.
        let mut head = Vec::new();
        let mut probe_link: Option<String> = None;
        // The token gates the peek too: a stop asked for mid-peek must not keep spending listings
        // and mints in search of a probe leaf nobody will measure.
        while head.len() < PEEK_LIMIT && !cancel.is_cancelled() {
            let Some(found) = jobs.next().await else {
                break;
            };
            let leaf = match &found {
                drive::Found::Leaf(job) => Some(job.link.clone()),
                _ => None,
            };
            head.push(found);
            if let Some(link) = leaf {
                probe_link = Some(link);
                break;
            }
        }
        let jobs = futures::stream::iter(head).chain(jobs);

        // The tier is worth one round trip only when there is something to measure, so a fully
        // resumed run asks the membership service for nothing either — the same no-calls property the
        // gate probe already preserves. `tier()` rather than the cached `vip` flag: a notice has to say
        // which tier it judged, and `unknown` is not the same answer as `free`.
        let detector = match probe_link {
            // A stop that landed during the peek earns no probe either: the measurement would
            // describe a line no file of this run will use.
            Some(link) if !cancel.is_cancelled() => {
                let tier = self.tier().await;
                // A premium session earns no notice, so it pays no probe either: no measurement of
                // that tier's ceiling exists, and a request plus a megabyte with no beneficiary is a
                // cost for nothing. An `unknown` tier is measured like a free one — the probe
                // describes this line, not a tier.
                let expectation = if tier == "premium" {
                    tracing::debug!(
                        "a premium session gets no throughput notice, so it pays no probe: \
                         no measurement of that tier's ceiling exists"
                    );
                    None
                } else {
                    crate::cap::probe(wire, &link).await
                };
                crate::cap::Detector::new(expectation, &tier, wire.dumping())
            }
            // Nothing with work to do inside the peek window — or a run already stopped: no
            // expectation to judge against, so the run stays silent and owes no membership ask.
            _ => None,
        };
        // The watcher takes over the caller's sink for everything below — chunk bytes, rows opened and
        // retired — because it has to see exactly what the faces see. A second accounting path would
        // drift from the bar the first time one of them counted a resumed byte.
        let (watched, notices) = crate::cap::watching(report.clone(), detector);
        // Which rows `Started` opened and no retirement closed, so a cancel can retire exactly
        // those. The tracker sits between the pulls and the watcher, and forwards everything, so
        // the watcher still sees exactly what the faces see.
        let opened = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let tracked = track_open_rows(watched, Arc::clone(&opened));
        let report = &tracked;

        let mut files = Vec::new();
        let mut failures = Vec::new();
        // Every captured value is a copy of a reference owned by this frame, never a borrow of the
        // closure's own state — which is what lets the stream's future be polled after the closure
        // returns it.
        let state_dir = &self.paths.state_dir;
        let force = fetch.force;
        let _budget = self.transfer_pool.register_op(fetch.concurrency.max(1));
        let pool = &self.transfer_pool;
        let next_id = &AtomicU64::new(1);
        let pulls = jobs.map(move |found| {
            let report = report.clone();
            async move {
                match found {
                    drive::Found::Complete {
                        relative, bytes, ..
                    } => {
                        let target = match safe_join(root, &relative) {
                            Ok(t) => t,
                            Err(e) => {
                                let reason = e.to_string();
                                report(Event::Failed {
                                    id: None,
                                    path: relative.clone(),
                                    reason: reason.clone(),
                                });
                                return Pulled::Failed(Failure {
                                    path: relative,
                                    reason,
                                });
                            }
                        };
                        // Already on disk: retire a row exactly as a fetched file does, so the
                        // renderer's counts stay whole, but pull nothing.
                        let id = next_id.fetch_add(1, Ordering::Relaxed);
                        let outcome = crate::transfer::Outcome {
                            target,
                            bytes,
                            disposition: crate::transfer::Disposition::AlreadyComplete,
                            resumed_from: 0,
                            md5: None,
                            md5_expected: None,
                            md5_matched: None,
                            md5_provenance: None,
                        };
                        report(Event::Fetched {
                            id,
                            outcome: outcome.clone(),
                        });
                        Pulled::Done(outcome)
                    }
                    drive::Found::Leaf(job) => {
                        let target = match safe_join(root, &job.relative) {
                            Ok(t) => t,
                            Err(e) => {
                                let reason = e.to_string();
                                report(Event::Failed {
                                    id: None,
                                    path: job.path.clone(),
                                    reason: reason.clone(),
                                });
                                return Pulled::Failed(Failure {
                                    path: job.path,
                                    reason,
                                });
                            }
                        };
                        let _permit = match pool.acquire(cancel).await {
                            Ok(permit) => permit,
                            Err(_) => return Pulled::Cancelled,
                        };
                        let id = next_id.fetch_add(1, Ordering::Relaxed);
                        let mut link = job.link.clone();
                        let mut retried = false;
                        let pulled = loop {
                            let attempt = crate::transfer::pull(
                                wire,
                                crate::transfer::Item {
                                    dlink: &link,
                                    target: &target,
                                    state_dir,
                                    size: job.size,
                                    md5: job.md5.as_deref(),
                                    force,
                                    spans: fetch.spans,
                                    progress: Some(crate::transfer::Progress {
                                        report: report.clone(),
                                        id,
                                    }),
                                    cancel,
                                    source: Some(source.clone()),
                                },
                            )
                            .await;
                            match attempt {
                                // One retry with a freshly minted link on transport-level
                                // failures; the `.part` resumes it where the attempt stopped.
                                Err(e) if !retried && retryable_link_error(&e) => {
                                    retried = true;
                                    match relink {
                                        Some(relink) => match relink.get(&job.path).await {
                                            Ok(fresh) => {
                                                tracing::info!(path = %job.path, "re-minted the download link after a transport failure; retrying");
                                                link = fresh;
                                                continue;
                                            }
                                            Err(re) => {
                                                tracing::warn!(error = %re, path = %job.path, "could not re-mint the download link");
                                                break Err(e);
                                            }
                                        },
                                        None => break Err(e),
                                    }
                                }
                                other => break other,
                            }
                        };
                        match pulled {
                            Ok(outcome) => {
                                report(Event::Fetched {
                                    id,
                                    outcome: outcome.clone(),
                                });
                                Pulled::Done(outcome)
                            }
                            Err(TeraBoxError::Cancelled) => {
                                // A stopped pull is not a failed one: no `Failed` line may blame
                                // the service for the user's choice. The drain retires the row
                                // this pull opened as cancelled, with every other row still open.
                                Pulled::Cancelled
                            }
                            Err(e) => {
                                let failure = Failure {
                                    path: job.path,
                                    reason: e.to_string(),
                                };
                                // The id travels even though the pull failed: `Started` may have fired
                                // before the body broke mid-transfer, and a row that was opened has to
                                // be retired wherever the failure came from.
                                report(Event::Failed {
                                    id: Some(id),
                                    path: failure.path.clone(),
                                    reason: failure.reason.clone(),
                                });
                                Pulled::Failed(failure)
                            }
                        }
                    }
                    drive::Found::Failure { path, reason } => {
                        // No id: the walk never opened a row for a file it could not even resolve.
                        report(Event::Failed {
                            id: None,
                            path: path.clone(),
                            reason: reason.clone(),
                        });
                        Pulled::Failed(Failure { path, reason })
                    }
                }
            }
        });
        // `max(1)`: `buffer_unordered(0)` panics, and a `--concurrency 0` from a script should mean
        // "slowest", not "crash". The drain lives in a block of its own so a cancel drops the
        // pinned stream — and every in-flight pull future with it — before the retirement events
        // are emitted. Not `Unpin` (it holds the walk's non-`Unpin` future), so it is pinned on the
        // stack rather than boxed: this stream never outlives the function, so erasing its type
        // would cost a heap allocation for nothing.
        let stopped = {
            let pulls = pulls.buffer_unordered(fetch.concurrency.max(1));
            futures::pin_mut!(pulls);
            let mut stopped = false;
            while !stopped {
                // `biased`: a stop already asked for must not race one more item through — the
                // token is checked before the stream is advanced again.
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => { stopped = true; None }
                    item = pulls.next() => item,
                };
                let Some(item) = next else { break };
                match item {
                    Pulled::Done(outcome) => files.push(outcome),
                    Pulled::Failed(failure) => failures.push(failure),
                    Pulled::Cancelled => stopped = true,
                }
            }
            stopped
        };
        if stopped {
            // No `Done`: the totals were never finalized, and a renderer told the walk ended would
            // compute an ETA for a run that is not happening. Files already sealed stay sealed on
            // disk; the uniform answer for the run is the typed cancel.
            retire_open_rows(report, &opened);
            return Err(TeraBoxError::Cancelled);
        }
        // After the last pull, not before it: a renderer computing an ETA needs both that no more
        // files will appear and that nothing is still in flight.
        report(Event::Done);
        Ok(Report {
            path: dir.to_string(),
            kind: Kind::Folder,
            files,
            failures,
            notices: std::mem::take(&mut *notices.lock().expect("notices")),
        })
    }

    /// Every transfer left incomplete in the state dir (downloads and uploads), oldest activity last.
    pub fn transfers(&self) -> Vec<crate::transfer::Job> {
        let mut jobs = crate::transfer::incomplete(&self.paths.state_dir);
        jobs.extend(crate::upload::incomplete(&self.paths.state_dir));
        jobs.sort_by_key(|job| job.age_secs.unwrap_or(u64::MAX));
        jobs
    }

    /// Decide which partials a clean would remove, without removing anything.
    ///
    /// Deliberately split from [`transfers_prune`](Self::transfers_prune). The architecture promises
    /// that nothing is deleted without being named first, and a function that decided and deleted in
    /// one pass could only ever report what it had already done — the names would arrive after the
    /// fact, which is no protection at all.
    ///
    /// Two kinds of row survive any cutoff. One cannot be pruned honestly: with no readable mtime
    /// there is nothing proving it is old, and deleting what you cannot date is how a tool eats a live
    /// download. The other is a refusal on purpose: a complete partial is every byte of a download
    /// already paid for, and re-running `get` renames it in place, so removing it would turn finished
    /// work into a re-fetch. `force` overrides that judgement and nothing else — it is not the lever
    /// that makes an undateable row deletable.
    pub fn transfers_prune_plan(&self, older_than: std::time::Duration, force: bool) -> Cleanup {
        let mut removed = Vec::new();
        let mut refused = Vec::new();
        for job in self.transfers() {
            let Some(age) = job.age_secs else {
                refused.push(Refused {
                    key: job.key,
                    target: job.target,
                    reason: "undated: no last-byte time, so nothing can prove it is old",
                });
                continue;
            };
            if std::time::Duration::from_secs(age) < older_than {
                continue; // not old enough to be anyone's garbage yet
            }
            if job.state == crate::transfer::State::ReadyToFinish && !force {
                refused.push(Refused {
                    key: job.key,
                    target: job.target,
                    reason: "complete: every byte is present, so `terabox get` renames it in place",
                });
                continue;
            }
            removed.push(job);
        }
        Cleanup { removed, refused }
    }

    /// Remove exactly the named partials. The keys are meant to come from a plan already printed, so
    /// nothing can be deleted that the user has not seen.
    pub fn transfers_prune(&self, keys: &[String]) -> Result<()> {
        for key in keys {
            let res = if key.starts_with(crate::upload::KEY_PREFIX) {
                crate::upload::discard(&self.paths.state_dir, key)
            } else {
                crate::transfer::discard(&self.paths.state_dir, key)
            };
            res.map_err(|e| TeraBoxError::Storage(format!("{key}: {e}")))?;
        }
        Ok(())
    }

    /// Where output goes: `--to` wins, then the directory `resolve_account` resolved for this
    /// profile — its own, the install's, or what the declarative layers declare below each — then
    /// the working directory. Shared by both branches so a file and a folder cannot disagree about
    /// what `--to` meant.
    pub(super) fn target_base(
        &self,
        fetch: &Fetch,
        account: &ActiveAccount,
    ) -> Result<std::path::PathBuf> {
        Ok(match fetch.to.as_deref() {
            Some(explicit) => explicit.to_path_buf(),
            None => account
                .target_dir
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| std::path::PathBuf::from(".")),
        })
    }

    /// The drive folder a share is staged into: an explicit `--save-to`, then this profile's, then
    /// the client's own. Only the fallback route ever writes here; the direct route never touches
    /// the drive.
    pub(super) fn stage_dir(&self, fetch: &Fetch, account: &ActiveAccount) -> String {
        fetch
            .save_to
            .clone()
            .or_else(|| account.save_to.clone())
            .unwrap_or_else(|| DEFAULT_SAVE_TO.to_string())
    }
}

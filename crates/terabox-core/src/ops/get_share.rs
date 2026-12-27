use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures::stream::StreamExt;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::drive;
use crate::progress::{Event, Reporter};
use crate::wire::with_query;

impl Ops {
    /// [`get_share_with_password`](Self::get_share_with_password) with no caller password: the
    /// link's own `?pwd=` is the only one in play.
    pub async fn get_share(
        &self,
        account: Option<&str>,
        link: &str,
        fetch: &Fetch,
        reporter: &crate::progress::Reporter,
    ) -> Result<Report> {
        // A fresh token nobody cancels: the convenience wrapper is a run with no stop signal.
        self.get_share_with_password(
            account,
            link,
            None,
            fetch,
            reporter,
            &CancellationToken::new(),
        )
        .await
    }

    /// Fetch a share link: the file or folder tree, on local disk, one command.
    ///
    /// Two routes, tried in order. **Direct** (the default success path): the share tree is
    /// enumerated up front, then `share/download` hands a signed dlink per file — to a session
    /// dressed like the desktop client, the same dressing that opens `share/transfer` — and the
    /// transfer engine pulls those links straight into the destination. No drive copy, no save
    /// quota, no cleanup, and totals are exact from the first tick because enumeration precedes
    /// the pull. **Fallback**: if the server answers the direct link with its verification gate
    /// (`need verify_v2`), the share is instead saved into the drive (`fetch.save_to`) in
    /// ≤20-file batches, pulled from the staged copy, and the copy deleted again (`--keep-copy`
    /// keeps it; a failed pull always leaves it so a re-run resumes without a second save). Both
    /// routes are live-confirmed end to end.
    ///
    /// Re-running a direct pull skips finished files by the same local-state rules as any `get`;
    /// re-running a fallback pull finds the staged copies and skips the save. The fallback's
    /// stale trade-off, accepted: if the sharer replaces a file after the first save, the copy is
    /// the old one; re-save needs a manual delete or a different `--save-to`.
    ///
    /// A protected link is unlocked first: `share/verify` runs on the anonymous session, and the
    /// `merge_session` below merge-seeds the profile's cookies into the same jar, so the unlock
    /// ticket rides into the authenticated half. `password` overrides the link's own `?pwd=`.
    ///
    /// `cancel` is the run's stop signal — run identity, not request semantics, for the reason
    /// [`crate::transfer::Item::cancel`] gives. A stopped run answers [`TeraBoxError::Cancelled`]
    /// on either route; a fallback's staged copy is kept, exactly as a failed pull keeps it.
    pub async fn get_share_with_password(
        &self,
        account: Option<&str>,
        link: &str,
        password: Option<&str>,
        fetch: &Fetch,
        reporter: &crate::progress::Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        // A run stopped before it started owes no verify, no meta, no listing — the read-only
        // share work below is requests too, and a stopped run spends none of them.
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        use crate::share::ShareRef;
        let share = ShareRef::parse(link)?.with_password(password);
        self.anonymous_session().await?;
        self.ensure_verified(&share).await?;
        // Visit the share the way its own page does: `shorturlinfo` registers this session
        // against the share — skipping it has historically drawn `errno 400810` on the write
        // endpoints — and it carries the `sign`/`timestamp` pair the direct route signs with.
        let meta = self.share_meta(&share).await?;
        let ids = self.share_ids(&share).await?;
        let roots = self.share_full_dir(&share, "").await?;
        if roots.is_empty() {
            return Err(TeraBoxError::Server {
                errno: 0,
                message: format!("{}: the share lists no entries", share.code),
            });
        }
        // The folder rule of the drive, mirrored: a share whose payload is a folder (or more than
        // one entry) is a tree, and trees are asked for with -r. Checked before any save so a
        // refusal never leaves a copy behind in the drive.
        let folderish = roots.len() > 1 || roots.iter().any(|e| e.is_dir);
        if folderish && !fetch.recursive {
            let name = roots
                .first()
                .map(|e| e.name.clone())
                .unwrap_or_else(|| share.code.clone());
            return Err(TeraBoxError::NeedsRecursive(format!("share root {name}/")));
        }
        // The account is resolved only now, after the read-only share work above: reading the link
        // needs no session, and a link that turns out to be dead must not have spent a profile check
        // to find out.
        let account = self.resolve_account(account)?;
        self.merge_session(&account.email)?;

        match self
            .get_share_direct(
                &share, &ids, &meta, &roots, link, folderish, &account, fetch, reporter, cancel,
            )
            .await
        {
            Ok(report) => Ok(report),
            // The gate is the server's, not a bug: fall back to the route that answers to it.
            Err(TeraBoxError::ShareVerifyRequired) => {
                reporter(Event::Note {
                    message: "direct share download refused; falling back to saving the share into the drive first"
                        .to_string(),
                });
                self.get_share_via_drive(
                    &share, &ids, &roots, link, folderish, &account, fetch, reporter, cancel,
                )
                .await
            }
            Err(e) => Err(e),
        }
    }

    /// Save a share link's files directly into the signed-in account's drive without downloading
    /// the bytes locally.
    #[allow(clippy::too_many_arguments)]
    pub async fn share_save_to_drive(
        &self,
        account: Option<&str>,
        link: &str,
        password: Option<&str>,
        to: Option<&str>,
        solve_captcha: bool,
        reporter: &crate::progress::Reporter,
        cancel: &CancellationToken,
    ) -> Result<ShareSaveReport> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        use crate::share::ShareRef;
        let share = ShareRef::parse(link)?.with_password(password);
        self.anonymous_session().await?;
        self.ensure_verified(&share).await?;
        let _meta = self.share_meta(&share).await?;
        let ids = self.share_ids(&share).await?;
        let roots = self.share_full_dir(&share, "").await?;
        if roots.is_empty() {
            return Err(TeraBoxError::Server {
                errno: 0,
                message: format!("{}: the share lists no entries", share.code),
            });
        }
        let folderish = roots.len() > 1 || roots.iter().any(|e| e.is_dir);

        let account = self.resolve_account(account)?;
        self.merge_session(&account.email)?;
        let dest = drive_path(to.or(account.save_to.as_deref()).unwrap_or(DEFAULT_SAVE_TO));

        let mut paths = Vec::with_capacity(roots.len());
        let mut root_ids = Vec::with_capacity(roots.len());
        for root in &roots {
            let safe_name = crate::share::sanitize_entry_name(&root.name).ok_or_else(|| {
                TeraBoxError::Storage(format!(
                    "{}: refusing unsafe entry name in share: {}",
                    share.code, root.name
                ))
            })?;
            paths.push(drive_join(&dest, safe_name));
            let fs_id = root.fs_id.ok_or_else(|| TeraBoxError::Server {
                errno: 0,
                message: format!("{}: the share listing stopped reporting fs_id", share.code),
            })?;
            root_ids.push((safe_name, fs_id));
        }

        let (saved, skipped, folders) = if folderish {
            let (saved, skipped, folders) = self
                .save_share_tree(
                    &share,
                    &ids,
                    &dest,
                    &roots,
                    &account,
                    solve_captcha,
                    reporter,
                    cancel,
                )
                .await?;
            self.invalidate_write(&account.name, std::slice::from_ref(&dest), &[]);
            (saved, skipped, folders)
        } else {
            let mut missing = Vec::new();
            for (safe_name, fs_id) in root_ids {
                if !self.staged(&drive_join(&dest, safe_name)).await? {
                    missing.push(fs_id);
                }
            }
            let saved = missing.len();
            let skipped = roots.len().saturating_sub(saved);
            if !missing.is_empty() {
                self.share_save(
                    &ids,
                    &dest,
                    &missing,
                    &account.devuid,
                    solve_captcha,
                    reporter,
                    cancel,
                )
                .await?;
                self.invalidate_write(&account.name, std::slice::from_ref(&dest), &[]);
            }
            (saved, skipped, 0)
        };

        Ok(ShareSaveReport {
            link: link.to_string(),
            to: dest,
            kind: if folderish { Kind::Folder } else { Kind::File },
            saved,
            skipped,
            folders,
            paths,
        })
    }

    /// The direct route: enumerate the share, resolve one signed dlink per file, and hand the jobs
    /// to the same pull machinery a drive folder uses.
    ///
    /// The first file's link is resolved *before* any event fires: if the server gates the
    /// endpoint, the fallback route takes over before a bar ever exists, and the resolved link
    /// becomes the first job so the probe costs nothing. Every link after it resolves in a window
    /// ahead of demand ([`link_lookahead`]).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn get_share_direct(
        &self,
        share: &crate::share::ShareRef,
        ids: &crate::share::ShareIds,
        meta: &crate::share::ShareMeta,
        roots: &[crate::share::ShareEntry],
        link: &str,
        folderish: bool,
        account: &ActiveAccount,
        fetch: &Fetch,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        let tree = self.share_tree(share, roots, fetch.depth).await?;
        let base = self.target_base(fetch, account)?;
        std::fs::create_dir_all(&base)
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", base.display())))?;
        for dir in &tree.dirs {
            let path = safe_join(&base, dir)?;
            std::fs::create_dir_all(&path)
                .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", path.display())))?;
        }
        let kind = if folderish { Kind::Folder } else { Kind::File };
        if tree.files.is_empty() {
            // A share of empty folders is a success with nothing to fetch, and the directories
            // created above are the deliverable.
            reporter(Event::Kind {
                folder: folderish,
                path: link.to_string(),
            });
            reporter(Event::Destination { dir: base.clone() });
            reporter(Event::Planned { files: 0, bytes: 0 });
            reporter(Event::Done);
            return Ok(Report {
                path: link.to_string(),
                kind,
                files: vec![],
                failures: vec![],
                notices: vec![],
            });
        }

        // The link resolver is shared between the mint window (just-in-time links) and the retry
        // path (a transport failure re-mints through `share/download`). It takes `&self` and holds its
        // sign behind a lock that is never carried across a request, so a window of mints can be in
        // flight on one handle.
        let links = Arc::new(crate::share::ShareLinks::new(
            self,
            share,
            ids,
            meta,
            &account.devuid,
        ));
        // The probe is the first file that will actually need a link: it gates the route
        // before any event fires (a gate refusal falls back to the save route) and the
        // resolution is not wasted. A fully-resumed run probes nothing at all — there is no
        // fetch to gate, so it mints no links and makes no calls.
        let force = fetch.force;
        let probe = if force {
            Some(0)
        } else {
            tree.files
                .iter()
                .position(|leaf| safe_join(&base, &leaf.relative).is_ok_and(|p| !p.is_file()))
        };
        let first = match probe {
            Some(idx) => Some((idx, links.dlink(&tree.files[idx]).await?)),
            None => None,
        };

        reporter(Event::Kind {
            folder: folderish,
            path: link.to_string(),
        });
        reporter(Event::Destination { dir: base.clone() });
        let bytes = tree
            .files
            .iter()
            .fold(0u64, |sum, leaf| sum + leaf.size.unwrap_or(0));
        reporter(Event::Planned {
            files: tree.files.len(),
            bytes,
        });

        // Links mint in a window ahead of demand ([`link_lookahead`]) rather than one per freed slot,
        // and never for the whole tree: a dlink lives ~600 s, so an eager resolver would mint links for
        // files a slow pull has not reached. A file already on disk skips the resolution inside the same
        // window, which is what keeps resuming a big share cheap.
        let leaves = &tree.files;
        let base_ref = &base;
        let stream_links = Arc::clone(&links);
        // The gate closing mid-run stops the bleeding: mints that have not gone out are answered as
        // a named skip rather than by spending a request the server has already refused. Shared, and
        // checked before anything else, so a refused run keeps naming its remaining files exactly as
        // the serial resolver did — the window only widens how many were already in flight when the
        // door shut, it does not change what the files after it are called.
        let gated = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut first = first;
        let stream = futures::stream::iter(0..leaves.len())
            .map(move |i| {
                // Every captured value is a copy of a reference owned by this frame, never a borrow
                // of the closure's own state — which is what lets the async block outlive the call
                // that built it.
                let links = Arc::clone(&stream_links);
                let gated = Arc::clone(&gated);
                let leaf = &leaves[i];
                // The probe's link rides into the window as the file it was minted for, so the gate
                // probe costs nothing. Items are built in index order, so `take_if` finds it.
                let prefetched = first.take_if(|(idx, _)| *idx == i).map(|(_, link)| link);
                let share_path = leaf.share_path.clone();
                let relative = leaf.relative.clone();
                let size = leaf.size;
                let target = safe_join(base_ref, &leaf.relative);
                async move {
                    if cancel.is_cancelled() {
                        // The run was stopped: no link is minted for a file nobody will pull. The
                        // drain stops on the same token, so this item is dropped with the stream
                        // rather than reported — a cancelled file is not a failed one.
                        drive::Found::Failure {
                            path: share_path,
                            reason: "cancelled: the run was stopped before this link was minted"
                                .to_string(),
                        }
                    } else if let Err(e) = &target {
                        drive::Found::Failure {
                            path: share_path,
                            reason: e.to_string(),
                        }
                    } else if gated.load(Ordering::Relaxed) {
                        drive::Found::Failure {
                            path: share_path,
                            reason: "skipped: the share download gate closed mid-run".to_string(),
                        }
                    } else if !force && target.as_ref().is_ok_and(|t| t.is_file()) {
                        // Presence, not size — the same rule `transfer::pull` uses for its own
                        // already-complete early return, applied before a link is ever minted.
                        let bytes = target
                            .as_ref()
                            .ok()
                            .and_then(|t| std::fs::metadata(t).ok())
                            .map(|m| m.len())
                            .unwrap_or(0);
                        drive::Found::Complete {
                            path: share_path,
                            relative,
                            bytes,
                        }
                    } else {
                        // A mint that failed at the transport level is asked again, up to
                        // [`MINT_RETRIES`] times. The pull retry below cannot help here: it wraps
                        // `transfer::pull`, and a file whose link was never minted never reaches a pull
                        // at all, so a single refused `share/download` used to cost the file outright —
                        // and a burst of them, the whole run's worth of `!` lines.
                        let minted = match prefetched {
                            Some(link) => Ok(link),
                            None => {
                                let mut attempt = 0usize;
                                loop {
                                    match links.dlink(leaf).await {
                                        Err(e)
                                            if attempt < MINT_RETRIES
                                                && retryable_link_error(&e)
                                                && !cancel.is_cancelled() =>
                                        {
                                            attempt += 1;
                                            let wait = mint_retry_delay(&share_path, attempt);
                                            tracing::info!(
                                                path = %share_path,
                                                error = %e,
                                                attempt,
                                                after_ms = wait.as_millis() as u64,
                                                "the dlink mint failed at transport level; asking again"
                                            );
                                            tokio::time::sleep(wait).await;
                                        }
                                        // Out of attempts, or refused for a reason a repeat cannot fix:
                                        // the last answer is the one worth reporting.
                                        other => break other,
                                    }
                                }
                            }
                        };
                        match minted {
                            Ok(link) => drive::Found::Leaf(drive::Job {
                                path: share_path,
                                relative,
                                link,
                                size,
                                // No md5 on purpose: the share-saved record's digest demonstrably
                                // does not describe the served bytes (see architecture.md), and the
                                // share listing's own md5 field arrives empty. Size gates integrity.
                                md5: None,
                            }),
                            // A gate closing mid-run stops the bleeding: every remaining file is
                            // named as skipped rather than silently never fetched.
                            Err(e @ TeraBoxError::ShareVerifyRequired) => {
                                gated.store(true, Ordering::Relaxed);
                                drive::Found::Failure {
                                    path: share_path,
                                    reason: e.to_string(),
                                }
                            }
                            Err(e) => drive::Found::Failure {
                                path: share_path,
                                reason: e.to_string(),
                            },
                        }
                    }
                }
            })
            .buffer_unordered(link_lookahead(fetch.concurrency));
        futures::pin_mut!(stream);
        let relink = Relink::Share {
            links: Arc::clone(&links),
            leaves: Arc::new(
                tree.files
                    .iter()
                    .map(|leaf| (leaf.share_path.clone(), leaf.clone()))
                    .collect(),
            ),
        };
        // The manifest remembers the LINK, not the staged copies: re-running the link is what
        // re-stages correctly, and the staging dir is one route's implementation detail.
        let source = crate::transfer::SourceSpec {
            kind: crate::transfer::SourceKind::Share,
            path: link.to_string(),
            recursive: fetch.recursive,
            account: account.email.clone(),
        };
        let mut report = self
            .pull_all(
                stream,
                link,
                &base,
                fetch,
                reporter,
                Some(&relink),
                cancel,
                &source,
            )
            .await?;
        report.kind = kind;
        Ok(report)
    }

    /// The fallback route: save the share into the drive, pull the staged copies, then remove
    /// them. Slower and quota-bound, but it answers to sessions the direct route's dressing
    /// cannot convince.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn get_share_via_drive(
        &self,
        share: &crate::share::ShareRef,
        ids: &crate::share::ShareIds,
        roots: &[crate::share::ShareEntry],
        link: &str,
        folderish: bool,
        account: &ActiveAccount,
        fetch: &Fetch,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        let stage = drive_path(&self.stage_dir(fetch, account));
        // Every staged pull remembers the original link as its source, not the staging path.
        let source = crate::transfer::SourceSpec {
            kind: crate::transfer::SourceKind::Share,
            path: link.to_string(),
            recursive: fetch.recursive,
            account: account.email.clone(),
        };

        // The save. A single file keeps the direct save; a tree is walked in full, its folders
        // recreated under the stage, and its files saved in batches — the server caps one
        // transfer at 20 files (its `quantity_limit`) and queues each save asynchronously.
        // Existence is asked before saving because the transfer would otherwise duplicate a
        // re-run's files under `(1)` names, and duplicated copies in the user's drive is the
        // one mess this command must not make.
        if folderish {
            self.save_share_tree(
                share,
                ids,
                &stage,
                roots,
                account,
                fetch.solve_captcha,
                reporter,
                cancel,
            )
            .await?;
        } else {
            let mut missing = Vec::new();
            for root in roots {
                let safe_name = crate::share::sanitize_entry_name(&root.name).ok_or_else(|| {
                    TeraBoxError::Storage(format!(
                        "{}: refusing unsafe entry name in share: {}",
                        share.code, root.name
                    ))
                })?;
                let fs_id = root.fs_id.ok_or_else(|| TeraBoxError::Server {
                    errno: 0,
                    message: format!("{}: the share listing stopped reporting fs_id", share.code),
                })?;
                if !self.staged(&drive_join(&stage, safe_name)).await? {
                    missing.push(fs_id);
                }
            }
            if !missing.is_empty() {
                self.share_save(
                    ids,
                    &stage,
                    &missing,
                    &account.devuid,
                    fetch.solve_captcha,
                    reporter,
                    cancel,
                )
                .await?;
                // A share save is a drive write like any other: the folder it landed in just gained
                // rows no cached listing holds.
                self.invalidate_write(&account.name, std::slice::from_ref(&stage), &[]);
            }
        }

        // One drive pull per root entry: a file runs the single-file path, a folder runs the tree
        // walk with depth, concurrency and resume exactly as `get` does for a native folder.
        let mut files = Vec::new();
        let mut failures = Vec::new();
        let mut notices: Vec<crate::cap::Notice> = Vec::new();
        for root in roots {
            let safe_name = crate::share::sanitize_entry_name(&root.name).ok_or_else(|| {
                TeraBoxError::Storage(format!(
                    "{}: refusing unsafe entry name in share: {}",
                    share.code, root.name
                ))
            })?;
            let dest = drive_join(&stage, safe_name);
            // A cancel propagates out of the staged pull as `Err(Cancelled)` — the `?` keeps the
            // staged copy, exactly as a failed pull keeps it, so a re-run resumes without a
            // second save.
            let one = self
                .get_as(account, &dest, fetch, reporter, cancel, Some(&source))
                .await?;
            files.extend(one.files);
            failures.extend(one.failures);
            // The staged pull is the one that saw the line, so its verdicts belong to the share.
            // Deduplicated by kind because a multi-root share runs one detector per root and each
            // would otherwise say the same sentence again: once per run is the promise.
            for notice in one.notices {
                if !notices.iter().any(|seen| seen.kind == notice.kind) {
                    notices.push(notice);
                }
            }
        }
        if failures.is_empty() && !fetch.keep_copy {
            // Best effort, and honest about it: the bytes are already local and verified, so a
            // failed delete must not flip a finished download into a failure. The name is logged
            // so the leftover is findable.
            for root in roots {
                let Some(safe_name) = crate::share::sanitize_entry_name(&root.name) else {
                    continue;
                };
                let staged_path = drive_join(&stage, safe_name);
                if let Err(e) = self.staged_delete(&staged_path, &account.devuid).await {
                    tracing::warn!(%e, path = %staged_path, "share copy left behind");
                }
            }
        }
        Ok(Report {
            path: link.to_string(),
            kind: if folderish { Kind::Folder } else { Kind::File },
            files,
            failures,
            notices,
        })
    }

    /// Walk the whole share and save every file under the stage, recreating the folder tree.
    /// Breadth-first, one directory at a time: list it fully, mkdir its subfolders in the drive,
    /// queue them, and batch-save its files. The root's entries arrive pre-listed because the
    /// guard pass already fetched them.
    // `share`/`ids`/`roots` are the anonymous read's answer, fetched once by the caller and handed
    // down; a struct to carry them would only rename the same arguments.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn save_share_tree(
        &self,
        share: &crate::share::ShareRef,
        ids: &crate::share::ShareIds,
        stage: &str,
        roots: &[crate::share::ShareEntry],
        account: &ActiveAccount,
        solve_captcha: bool,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<(usize, usize, usize)> {
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((stage.to_string(), roots.to_vec()));
        let mut saved_files = 0usize;
        let mut skipped_files = 0usize;
        let mut created_folders = 0usize;
        while let Some((drive_dir, entries)) = queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let mut files: Vec<(String, u64)> = Vec::new();
            let mut subs: Vec<String> = Vec::new();
            for entry in &entries {
                let safe_name =
                    crate::share::sanitize_entry_name(&entry.name).ok_or_else(|| {
                        TeraBoxError::Storage(format!(
                            "{}: refusing unsafe entry name in share: {}",
                            share.code, entry.name
                        ))
                    })?;
                if entry.is_dir {
                    let children = tokio::select! {
                        _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                        res = self.share_full_dir(share, &entry.path) => res?,
                    };
                    let sub = drive_join(&drive_dir, safe_name);
                    subs.push(sub.clone());
                    queue.push_back((sub, children));
                } else {
                    let fs_id = entry.fs_id.ok_or_else(|| TeraBoxError::Server {
                        errno: 0,
                        message: format!(
                            "{}: the share listing stopped reporting fs_id for {}",
                            share.code, entry.name
                        ),
                    })?;
                    files.push((safe_name.to_string(), fs_id));
                }
            }
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            // One batched probe for the whole level: a resumed share save re-walks folders the
            // earlier run already made, and `api/create` on an existing path stamps a
            // timestamped twin beside it (see [`Ops::ensure_drive_dirs`]).
            created_folders += subs.len();
            self.ensure_drive_dirs(&subs, &account.devuid).await?;
            if files.is_empty() {
                continue;
            }
            let targets: Vec<String> = files
                .iter()
                .map(|(name, _)| drive_join(&drive_dir, name))
                .collect();
            let present = self.staged_set(&targets).await?;
            let missing: Vec<u64> = files
                .iter()
                .zip(&targets)
                .filter(|(_, target)| !present.contains(target.as_str()))
                .map(|((_, fs_id), _)| *fs_id)
                .collect();
            skipped_files += files.len().saturating_sub(missing.len());
            if missing.is_empty() {
                continue;
            }
            reporter(Event::Note {
                message: format!("saving {} share file(s) into {drive_dir} …", missing.len()),
            });
            self.share_save(
                ids,
                &drive_dir,
                &missing,
                &account.devuid,
                solve_captcha,
                reporter,
                cancel,
            )
            .await?;
            saved_files += missing.len();
            // Every folder a share tree was saved into gained rows no cached listing holds.
            self.invalidate_write(&account.name, std::slice::from_ref(&drive_dir), &[]);
        }
        Ok((saved_files, skipped_files, created_folders))
    }

    /// Save the chosen fs_ids into `stage`, in the batches the server allows, waiting out its
    /// async queue, and answering the anti-bot challenge if one is ever raised.
    ///
    /// Server behaviour, all live-confirmed: one transfer saves at most the `quantity_limit` it
    /// announces on *every* answer (20 on free accounts; 500 is the paid default) — a larger ask
    /// returns `errno 120` top-level or per item; a transfer fired while
    /// the previous async save is still queued answers `errno 111` and succeeds on retry; the
    /// destination directory must already exist or the call answers `errno 2`. The batch size
    /// follows the server's announcement rather than hardcoding the free tier's, and halves
    /// (boundedly) if a quota refusal ever shows the announcement wrong.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn share_save(
        &self,
        ids: &crate::share::ShareIds,
        stage: &str,
        fs_ids: &[u64],
        devuid: &str,
        solve_captcha: bool,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        self.ensure_drive_dir(stage, devuid).await?;
        /// The free tier's allowance: the starting batch until the first answer announces this
        /// account's real one.
        const FREE_BATCH: usize = 20;
        /// A ceiling so a surprise announcement cannot become one absurd request; the
        /// endpoint's own paid default is 500.
        const MAX_BATCH: usize = 500;
        let mut batch = FREE_BATCH.min(fs_ids.len()).max(1);
        let mut start = 0usize;
        let mut quota_shrinks = 0u32;
        let mut captcha_used = false;
        'batches: while start < fs_ids.len() {
            let mut waits = 0u32;
            loop {
                if cancel.is_cancelled() {
                    return Err(TeraBoxError::Cancelled);
                }
                let end = (start + batch).min(fs_ids.len());
                let value = tokio::select! {
                    _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                    res = self.share_transfer(ids, stage, &fs_ids[start..end], devuid) => res?,
                };
                let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
                match errno {
                    0 => {
                        // A success announces the account's real allowance: premium accounts
                        // say more than the free 20, and later batches follow it.
                        if let Some(announced) = announced_quantity_limit(&value) {
                            batch = announced.clamp(1, MAX_BATCH);
                        }
                        start = end;
                        continue 'batches;
                    }
                    // The previous save is still in flight server-side; wait it out with a
                    // bounded backoff (2s, 4s, 8s, 8s…) rather than hammering the queue.
                    111 if waits < 8 => {
                        waits += 1;
                        let secs = u64::from(2u32.saturating_pow(waits.min(3)));
                        tokio::select! {
                            _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                            _ = tokio::time::sleep(std::time::Duration::from_secs(secs)) => {}
                        }
                        continue;
                    }
                    // The verify gate should be open with the desktop dressing; if the server
                    // ever raises it (or its dragdrop sibling) again, answer it the way the
                    // desktop app does — solve, then replay — exactly once per save.
                    400810 | 400310 | 460030 if solve_captcha && !captcha_used => {
                        captcha_used = true;
                        let logid = crate::captcha::relay_logid(&value);
                        reporter(Event::Note {
                            message: "server wants an anti-bot check before saving the share; solving it…"
                                .to_string(),
                        });
                        match crate::captcha::unlock(self.wire(), logid.as_deref()).await {
                            Ok(_) => continue,
                            Err(e) => {
                                tracing::warn!(%e, "anti-bot challenge failed");
                                return Err(TeraBoxError::ShareVerifyRequired);
                            }
                        }
                    }
                    400810 | 400310 | 460030 => return Err(TeraBoxError::ShareVerifyRequired),
                    // A quota refusal means the batch outran what the account may save at once:
                    // shrink to a smaller announcement if the refusal carries one, else halve
                    // (boundedly), and retry the same range.
                    _ if transfer_hit_quota(&value) && batch > 1 && quota_shrinks < 3 => {
                        quota_shrinks += 1;
                        batch = announced_quantity_limit(&value)
                            .map(|a| a.clamp(1, MAX_BATCH))
                            .filter(|a| *a < batch)
                            .unwrap_or_else(|| (batch / 2).max(1));
                        continue;
                    }
                    _ => return Err(Self::transfer_refusal(&value)),
                }
            }
        }
        Ok(())
    }

    /// One `share/transfer` POST in the desktop renderer's exact shape — every field in the
    /// **query** (`scene=purchased_list`, `async=1`, `ondup=newcopy`, `order=asc`, `root=1`,
    /// `by=name`, `is_home_link=0`, `shareid`, `from`, `fsidlist` as a JSON array, `path`), an
    /// empty body, and the desktop common params. That param set is what clears the `verify_v2`
    /// gate which refuses every web-style session (live-confirmed, including a devuid that was
    /// never registered anywhere).
    pub(super) async fn share_transfer(
        &self,
        ids: &crate::share::ShareIds,
        stage: &str,
        fs_ids: &[u64],
        devuid: &str,
    ) -> Result<serde_json::Value> {
        let mut query = vec![
            ("scene", "purchased_list".to_string()),
            ("async", "1".to_string()),
            ("ondup", "newcopy".to_string()),
            ("order", "asc".to_string()),
            ("root", "1".to_string()),
            ("by", "name".to_string()),
            ("is_home_link", "0".to_string()),
            ("shareid", ids.shareid.clone()),
            ("from", ids.uk.clone()),
            ("fsidlist", serde_json::to_string(fs_ids).expect("numbers")),
            ("path", stage.to_string()),
        ];
        query.extend(
            self.wire()
                .endpoints
                .desktop_query(devuid, self.vip_param().await),
        );
        let url = with_query(self.wire().endpoints.share_transfer(), &query);
        self.wire().post_form(url, vec![]).await
    }

    /// Name a refused transfer. The per-item payload decides between the save quota (`120`),
    /// the async queue (`111` past its retry budget), and a plain server refusal; item errno 4
    /// on a whole-share retry means the file exists at that exact path already or the share is
    /// the account's own, and surfaces with its code rather than a guess.
    pub(super) fn transfer_refusal(value: &serde_json::Value) -> TeraBoxError {
        let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(-1);
        let item_errnos: Vec<i64> = value
            .get("info")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("errno").and_then(|v| v.as_i64()))
                    .collect()
            })
            .unwrap_or_default();
        if errno == 120 || item_errnos.contains(&120) {
            let limit = value
                .get("quantity_limit")
                .and_then(|v| v.as_u64())
                .map(|l| format!(" (the server's limit is {l})"))
                .unwrap_or_default();
            return TeraBoxError::AccountCapReached(format!(
                "the account's share-save quota is exhausted{limit}"
            ));
        }
        let message = text(value, &["errmsg", "error_msg", "message", "show_msg"])
            .filter(|m| !m.is_empty())
            .or_else(|| {
                (!item_errnos.is_empty()).then(|| format!("per-file refusals: {item_errnos:?}"))
            })
            .unwrap_or_else(|| "share/transfer refused".to_string());
        TeraBoxError::Server { errno, message }
    }

    /// Which of these drive paths already exist, asked in `filemetas` batches. An item answers
    /// `errno -9` when its path is missing; anything else is a file on disk. Items are matched
    /// back by their reported path, falling back to the request order.
    ///
    /// Kept for the share-save staging, where a wrong "missing" costs a re-save of a transient
    /// copy, not a twin of a user file. The push probe does *not* use it: live-confirmed, a batch
    /// with any missing member can come back `{"errno":12,"info":[{"errno":-9}]}` — every
    /// present path in the batch hidden with it — which is the failure [`Ops::staged_listing`]
    /// exists to avoid. Callers must not read the absence of a path here as proof of absence.
    pub(super) async fn staged_set(
        &self,
        paths: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        let mut present = std::collections::HashSet::new();
        for batch in path_batches(paths, String::as_str) {
            let chunk: Vec<String> = batch.iter().map(|&i| paths[i].clone()).collect();
            let mut query = self.wire().endpoints.web_query();
            query.push(("target", serde_json::to_string(&chunk).expect("strings")));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.filemetas(), &query)
                .await?;
            let Some(items) = value.get("info").and_then(|v| v.as_array()) else {
                continue; // no info at all: nothing confirmed present in this batch
            };
            for (i, item) in items.iter().enumerate() {
                if item.get("errno").and_then(|v| v.as_i64()) == Some(-9) {
                    continue;
                }
                match item.get("path").and_then(|v| v.as_str()) {
                    Some(p) => {
                        present.insert(p.to_string());
                    }
                    None => {
                        if let Some(p) = chunk.get(i) {
                            present.insert(p.clone());
                        }
                    }
                }
            }
        }
        Ok(present)
    }

    /// Which of these drive paths exist, and what the drive records beside each: its length and
    /// whether it is a folder.
    ///
    /// Read from full listings of the parents, never from batched `filemetas`: asked about paths
    /// of which any one is missing, the live service collapses the whole answer to
    /// `{"errno":12,"info":[{"errno":-9}]}` — the entries for the paths that *do* exist vanish
    /// with it (live-confirmed on a wire dump of a 2-present-1-missing batch). A resume probe
    /// built on that answer re-uploads the hidden files, and the service's default `ondup` files
    /// each arrival under a timestamped name beside the original: a killed 1937-file push
    /// re-run lost 52 finished files that way while reporting the other 416 as collisions. A
    /// listing cannot lie like that — it reports every present member in one call and omits the
    /// absent ones silently, which is exactly the shape this probe needs. One call per distinct
    /// parent, paged; a parent that does not exist certainly holds none of the paths, and that
    /// question is a *single-target* `filemetas` read — the one batch size the endpoint answers
    /// honestly.
    ///
    /// Length is the whole identity proof a push gets, because this service's recorded digest
    /// describes neither the bytes nor anything digest-shaped (see [`crate::upload::verify`]); a
    /// listed file always answers a length, so an absent one is simply not in the map.
    pub(super) async fn staged_listing(
        &self,
        paths: &[String],
    ) -> Result<std::collections::HashMap<String, (Option<u64>, bool)>> {
        let mut parents: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for path in paths {
            parents
                .entry(crate::upload::parent_of(path))
                .or_default()
                .push(path.clone());
        }
        let mut staged = std::collections::HashMap::new();
        for (parent, wanted) in parents {
            if !self.drive_dir_exists(&parent).await? {
                continue;
            }
            let mut start = 0usize;
            let page = crate::drive::page_size();
            let wanted: std::collections::HashSet<&str> =
                wanted.iter().map(String::as_str).collect();
            loop {
                let (entries, failure) = self.list_page(&parent, start, page).await;
                if !failure.is_empty() {
                    // The parent was there a moment ago, so the read failed — and guessing past
                    // a failed listing is how finished files become timestamped twins.
                    return Err(TeraBoxError::Internal(format!(
                        "{parent}: the listing failed{failure} and the push cannot know what it already holds"
                    )));
                }
                let shown = entries.len();
                for entry in entries {
                    if wanted.contains(entry.path.as_str()) {
                        staged.insert(entry.path, (Some(entry.size), entry.is_dir));
                    }
                }
                if shown < page {
                    break;
                }
                start += page;
            }
        }
        Ok(staged)
    }

    /// Does a staged copy of this name already sit in the drive?
    pub(super) async fn staged(&self, path: &str) -> Result<bool> {
        self.drive_path_exists(path).await
    }

    /// Delete a staged drive path. The typed-error wrapper around [`Ops::filemanager_delete`]:
    /// the caller (the share fallback's cleanup) wants a plain `Result`, and its comment is the
    /// one that explains why a failed cleanup must not flip a finished download into a failure.
    pub(super) async fn staged_delete(&self, path: &str, devuid: &str) -> Result<()> {
        let value = self.filemanager_delete(&[path.to_string()], devuid).await?;
        let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        if errno != 0 {
            return Err(filemanager_refusal(&value, path));
        }
        Ok(())
    }

    /// Redeem a `terabox://transfer/?browserid=…&seq=…` web-to-desktop invoker ticket and pull
    /// the queued files into the destination directory.
    ///
    /// The redemption sequence:
    /// 1. Requires a signed-in account (`resolve_account` + `use_session`).
    /// 2. Fetches the queued payload via `api/invoker/ack` (`browserid`, `deviceId`, `seq`).
    ///    (`api/invoker/register` is skipped — live probing confirms `www.terabox.com` returns
    ///    HTTP 404 on `/api/invoker/register`, whereas `/api/invoker/ack` is live and independent.)
    /// 3. Parses `info`:
    ///    - `download_share_items`: DES-ECB decrypts the base64 ciphertext with `"B8ec24ca"`,
    ///      walks any folder entries (`isdir != 0` / `isenum != 0`) via signed `POST /api/sharedownload`,
    ///      and pulls every leaf file's pre-signed `dlink` through `pull_all`.
    ///    - `download_self_items`: pulls each own-drive file or folder via `get_as`.
    pub async fn get_invoker_with_progress(
        &self,
        account: Option<&str>,
        browser_id: &str,
        seq: &str,
        fetch: &Fetch,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let browser_id = browser_id.trim();
        let seq = seq.trim();
        if browser_id.is_empty() || seq.is_empty() {
            return Err(TeraBoxError::Internal(
                "invoker link is missing browserid or seq".to_string(),
            ));
        }

        let primary = self.resolve_account(account)?;
        let mut candidates = vec![primary.clone()];
        if account.is_none()
            && let Ok(cfg) = crate::config::Config::load(&self.paths)
        {
            for name in cfg.accounts.keys() {
                if name != &primary.name
                    && let Ok(other) = self.resolve_account(Some(name))
                {
                    candidates.push(other);
                }
            }
        }

        // Probe the active account first; if `api/invoker/ack` returns an empty `task_info` (the
        // ticket was queued under a different logged-in browser account), transparently try the
        // remaining registered profiles for this download without changing the active profile.
        let mut matched: Option<(ActiveAccount, u8, serde_json::Value)> = None;
        let mut first_err: Option<TeraBoxError> = None;
        for (idx, cand) in candidates.iter().enumerate() {
            if cancel.is_cancelled() {
                let _ = self.use_session(&primary.email);
                return Err(TeraBoxError::Cancelled);
            }
            if let Err(e) = self.use_session(&cand.email) {
                if idx == 0 {
                    first_err = Some(e);
                }
                continue;
            }
            match self.ack_invoker_for(cand, browser_id, seq).await {
                Ok(Some((vip, info_val))) => {
                    matched = Some((cand.clone(), vip, info_val));
                    break;
                }
                Ok(None) => continue,
                Err(TeraBoxError::AuthExpired) if idx > 0 => continue,
                Err(e) => {
                    if idx == 0 && candidates.len() > 1 && matches!(e, TeraBoxError::AuthExpired) {
                        first_err = Some(e);
                        continue;
                    }
                    if idx > 0 {
                        let _ = self.use_session(&primary.email);
                    }
                    return Err(e);
                }
            }
        }

        let Some((chosen, vip, info_val)) = matched else {
            let _ = self.use_session(&primary.email);
            if let Some(e) = first_err {
                return Err(e);
            }
            return Err(TeraBoxError::Server {
                errno: 0,
                message: format!(
                    "invoker ticket {seq} has no queued task (expired, already consumed, or queued under an unregistered account)"
                ),
            });
        };

        let switched = chosen.email != primary.email;
        if switched {
            tracing::info!(
                from = %primary.name,
                to = %chosen.name,
                "invoker ticket matched another registered profile; scoping download to it"
            );
        }

        let label = format!("terabox://transfer/?seq={seq}");
        let result = if let Some(share_raw) = info_val.get("download_share_items") {
            let items_res: Result<serde_json::Value> = match share_raw {
                serde_json::Value::String(b64) => {
                    crate::wire::crypto::decrypt_invoker_share_items(b64).and_then(|decrypted| {
                        serde_json::from_str::<serde_json::Value>(&decrypted).map_err(|e| {
                            TeraBoxError::Internal(format!(
                                "invoker download_share_items JSON parse failed: {e}"
                            ))
                        })
                    })
                }
                v @ serde_json::Value::Array(_) => Ok(v.clone()),
                _ => Err(TeraBoxError::Internal(
                    "invoker download_share_items has unexpected shape".to_string(),
                )),
            };
            match items_res {
                Ok(items_val) => match items_val.as_array() {
                    Some(items) => {
                        let (dl_account, dl_vip) = if switched && fetch.invoker_handover {
                            if self.use_session(&primary.email).is_ok() {
                                let primary_vip = self.vip_param().await;
                                tracing::info!(
                                    from = %chosen.name,
                                    to = %primary.name,
                                    vip = primary_vip,
                                    "handing off invoker share download to active profile"
                                );
                                (&primary, primary_vip)
                            } else {
                                (&chosen, vip)
                            }
                        } else {
                            (&chosen, vip)
                        };
                        self.pull_invoker_share_items(
                            &label, items, dl_account, dl_vip, fetch, reporter, cancel,
                        )
                        .await
                    }
                    None => Err(TeraBoxError::Internal(
                        "invoker download_share_items is not an array".to_string(),
                    )),
                },
                Err(e) => Err(e),
            }
        } else if let Some(self_items) = info_val
            .get("download_self_items")
            .and_then(|v| v.as_array())
        {
            self.pull_invoker_self_items(&label, self_items, &chosen, fetch, reporter, cancel)
                .await
        } else {
            Err(TeraBoxError::Server {
                errno: 0,
                message: format!("invoker ticket {seq} carries no downloadable items"),
            })
        };

        if switched {
            let _ = self.use_session(&primary.email);
        }
        result
    }

    async fn ack_invoker_for(
        &self,
        account: &ActiveAccount,
        browser_id: &str,
        seq: &str,
    ) -> Result<Option<(u8, serde_json::Value)>> {
        let vip = self.vip_param().await;
        // Fetch sequence payload from api/invoker/ack directly.
        // Live probing confirms www.terabox.com/api/invoker/register returns HTTP 404, while
        // api/invoker/ack is live and returns the queued payload without prior registration.
        let mut ack_query = self.wire().endpoints.desktop_query(&account.devuid, vip);
        ack_query.push(("browserid", browser_id.to_string()));
        ack_query.push(("deviceId", account.devuid.clone()));
        ack_query.push(("seq", seq.to_string()));
        let ack_val = self
            .wire()
            .get_json(self.wire().endpoints.invoker_ack(), &ack_query)
            .await?;
        let ack_errno = ack_val.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        if ack_errno == -6 {
            return Err(TeraBoxError::AuthExpired);
        }
        if ack_errno != 0 {
            return Err(TeraBoxError::Server {
                errno: ack_errno,
                message: text(&ack_val, &["errmsg", "error_msg", "show_msg", "message"])
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("api/invoker/ack refused for seq {seq}")),
            });
        }

        // Live TeraBox returns `task_info` (empty string when the seq expired, was already
        // consumed, or belongs to a different account); `info` is read as a fallback.
        let raw_payload = ["task_info", "info"]
            .into_iter()
            .filter_map(|k| ack_val.get(k))
            .find(|v| !matches!(v, serde_json::Value::String(s) if s.trim().is_empty()))
            .or_else(|| ack_val.get("task_info").or_else(|| ack_val.get("info")));
        match raw_payload {
            Some(serde_json::Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(serde_json::Value::String(s)) => {
                let parsed = serde_json::from_str::<serde_json::Value>(s).map_err(|e| {
                    TeraBoxError::Internal(format!(
                        "api/invoker/ack returned non-JSON task_info: {e}"
                    ))
                })?;
                Ok(Some((vip, parsed)))
            }
            Some(v @ serde_json::Value::Object(_)) => Ok(Some((vip, v.clone()))),
            _ => Ok(None),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn pull_invoker_share_items(
        &self,
        label: &str,
        root_items: &[serde_json::Value],
        account: &ActiveAccount,
        vip: u8,
        fetch: &Fetch,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        let mut dirs: Vec<String> = Vec::new();
        let mut leaves: Vec<(String, String, String, Option<u64>)> = Vec::new();
        let mut failures: Vec<Failure> = Vec::new();
        // Queue of (item_json, parent_relative_dir)
        let mut queue: std::collections::VecDeque<(serde_json::Value, String, String)> = root_items
            .iter()
            .cloned()
            .map(|v| (v, String::new(), String::new()))
            .collect();
        let folderish = root_items.len() > 1
            || root_items.iter().any(|v| {
                number_lenient(v, &["isdir", "is_dir"]).unwrap_or(0) != 0
                    || number_lenient(v, &["isenum", "is_enum"]).unwrap_or(0) != 0
            });

        while let Some((item, parent_rel, parent_raw_path)) = queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let raw_path = text(&item, &["path", "server_path", "server_filename", "name"])
                .unwrap_or_default();
            let raw_name = basename(&raw_path).unwrap_or(&raw_path);
            let Some(safe_name) = crate::share::sanitize_entry_name(raw_name) else {
                failures.push(Failure {
                    path: raw_path.clone(),
                    reason: format!("refusing unsafe entry name in invoker share: {raw_name}"),
                });
                continue;
            };
            // The first `api/sharedownload` call on a folder context returns the folder itself
            // again (with the exact same `path` and `islist=1` appended to `context`) before the
            // next call lists its children. Preserve `parent_rel` so we don't nest a duplicate
            // folder name on disk.
            let same_as_parent =
                !raw_path.is_empty() && !parent_raw_path.is_empty() && raw_path == parent_raw_path;
            let rel = if same_as_parent {
                parent_rel.clone()
            } else if parent_rel.is_empty() {
                safe_name.to_string()
            } else {
                format!("{parent_rel}/{safe_name}")
            };
            let is_dir = number_lenient(&item, &["isdir", "is_dir"]).unwrap_or(0) != 0;
            let is_enum = number_lenient(&item, &["isenum", "is_enum"]).unwrap_or(0) != 0;

            if is_dir || is_enum {
                let context = text(&item, &["context"]).unwrap_or_default();
                if context.is_empty() {
                    failures.push(Failure {
                        path: raw_path,
                        reason: "invoker share folder is missing enumeration context".to_string(),
                    });
                    continue;
                }
                match self
                    .enum_invoker_share_folder(&context, &account.devuid, vip, cancel)
                    .await
                {
                    Ok(children) => {
                        if !same_as_parent {
                            dirs.push(rel.clone());
                        }
                        for child in children {
                            queue.push_back((child, rel.clone(), raw_path.clone()));
                        }
                    }
                    Err(TeraBoxError::Cancelled) => return Err(TeraBoxError::Cancelled),
                    Err(e) => failures.push(Failure {
                        path: raw_path,
                        reason: e.to_string(),
                    }),
                }
            } else {
                let dlink = text(&item, &["dlink", "link"]).unwrap_or_default();
                if dlink.is_empty() {
                    failures.push(Failure {
                        path: raw_path,
                        reason: "invoker share file carries no download link".to_string(),
                    });
                    continue;
                }
                let size = number_lenient(&item, &["size"]);
                let path = if raw_path.is_empty() {
                    rel.clone()
                } else {
                    raw_path
                };
                leaves.push((path, rel, dlink, size));
            }
        }

        let base = self.target_base(fetch, account)?;
        std::fs::create_dir_all(&base)
            .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", base.display())))?;
        for dir in &dirs {
            let path = safe_join(&base, dir)?;
            std::fs::create_dir_all(&path)
                .map_err(|e| TeraBoxError::Storage(format!("{}: {e}", path.display())))?;
        }

        let kind = if folderish { Kind::Folder } else { Kind::File };
        reporter(Event::Kind {
            folder: folderish,
            path: label.to_string(),
        });
        reporter(Event::Destination { dir: base.clone() });
        let total_bytes: u64 = leaves.iter().map(|(_, _, _, sz)| sz.unwrap_or(0)).sum();
        reporter(Event::Planned {
            files: leaves.len(),
            bytes: total_bytes,
        });

        let force = fetch.force;
        let mut jobs: Vec<drive::Found> = Vec::with_capacity(leaves.len() + failures.len());
        for f in failures {
            jobs.push(drive::Found::Failure {
                path: f.path,
                reason: f.reason,
            });
        }
        for (path, relative, link, size) in leaves {
            match safe_join(&base, &relative) {
                Ok(target) if !force && target.is_file() => {
                    let bytes = std::fs::metadata(&target).map(|m| m.len()).unwrap_or(0);
                    jobs.push(drive::Found::Complete {
                        path,
                        relative,
                        bytes,
                    });
                }
                Ok(_) => {
                    jobs.push(drive::Found::Leaf(drive::Job {
                        path,
                        relative,
                        link,
                        size,
                        md5: None,
                    }));
                }
                Err(e) => {
                    jobs.push(drive::Found::Failure {
                        path,
                        reason: e.to_string(),
                    });
                }
            }
        }

        let source = crate::transfer::SourceSpec {
            kind: crate::transfer::SourceKind::Share,
            path: label.to_string(),
            recursive: folderish,
            account: account.email.clone(),
        };
        let mut report = self
            .pull_all(
                futures::stream::iter(jobs),
                label,
                &base,
                fetch,
                reporter,
                None,
                cancel,
                &source,
            )
            .await?;
        report.kind = kind;
        Ok(report)
    }

    async fn enum_invoker_share_folder(
        &self,
        context: &str,
        devuid: &str,
        vip: u8,
        cancel: &CancellationToken,
    ) -> Result<Vec<serde_json::Value>> {
        const PAGE: u32 = 200;
        const MAX_PAGES: u32 = 500;
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Nested `islist=1` contexts returned by `api/sharedownload` carry percent-encoded
        // `extra=%7B%22sekey%22%3A%22%22%7D`. Decode up front so both the HMAC signature and the
        // form-encoded POST body match what the server verifies without a wasted `errno 113` trip.
        let effective_context = percent_decode_context(context);
        let sign = crate::wire::crypto::sharedownload_sign(&effective_context, devuid, ts);
        let mut all = Vec::new();
        for page in 0..MAX_PAGES {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let start = page * PAGE;
            let mut query = vec![("start", start.to_string()), ("limit", PAGE.to_string())];
            query.extend(self.wire().endpoints.desktop_query(devuid, vip));
            query.push(("timestamp", ts.to_string()));
            query.push(("sign", sign.clone()));
            let url = with_query(self.wire().endpoints.sharedownload(), &query);
            let value = tokio::select! {
                _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                res = self.wire().post_raw_body(
                    url,
                    effective_context.clone(),
                    &[
                        ("Content-Type", "application/x-www-form-urlencoded"),
                        ("X-Download-From", "baiduyun"),
                    ],
                ) => res?,
            };
            let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            if errno != 0 {
                return Err(TeraBoxError::Server {
                    errno,
                    message: text(&value, &["errmsg", "error_msg", "show_msg", "message"])
                        .filter(|m| !m.is_empty())
                        .unwrap_or_else(|| "api/sharedownload refused".to_string()),
                });
            }
            let entries = value
                .get("list")
                .or_else(|| value.get("file_items"))
                .or_else(|| value.get("info"))
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            let short = entries.len() < PAGE as usize;
            all.extend(entries);
            if short {
                return Ok(all);
            }
        }
        Err(TeraBoxError::Server {
            errno: 0,
            message: "api/sharedownload folder kept filling pages".to_string(),
        })
    }

    async fn pull_invoker_self_items(
        &self,
        label: &str,
        items: &[serde_json::Value],
        account: &ActiveAccount,
        fetch: &Fetch,
        reporter: &Reporter,
        cancel: &CancellationToken,
    ) -> Result<Report> {
        let mut files = Vec::new();
        let mut failures = Vec::new();
        let mut notices: Vec<crate::cap::Notice> = Vec::new();
        let mut item_fetch = fetch.clone();
        item_fetch.recursive = true;
        let folderish = items.len() > 1
            || items
                .iter()
                .any(|v| number_lenient(v, &["isdir", "is_dir"]).unwrap_or(0) != 0);
        for item in items {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let Some(path) = text(item, &["path", "server_path"]).filter(|p| !p.is_empty()) else {
                continue;
            };
            match self
                .get_as(account, &path, &item_fetch, reporter, cancel, None)
                .await
            {
                Ok(one) => {
                    files.extend(one.files);
                    failures.extend(one.failures);
                    for notice in one.notices {
                        if !notices.iter().any(|seen| seen.kind == notice.kind) {
                            notices.push(notice);
                        }
                    }
                }
                Err(TeraBoxError::Cancelled) => return Err(TeraBoxError::Cancelled),
                Err(e) => failures.push(Failure {
                    path,
                    reason: e.to_string(),
                }),
            }
        }
        Ok(Report {
            path: label.to_string(),
            kind: if folderish { Kind::Folder } else { Kind::File },
            files,
            failures,
            notices,
        })
    }
}

/// Percent-decode `%XX` sequences in an `api/sharedownload` context string without touching `+`.
fn percent_decode_context(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

use std::collections::HashMap;

use super::*;
use crate::wire::with_query;

struct PlannedTransferItem {
    from: String,
    dest_dir: String,
    newname: String,
    to: String,
    target_known_free: bool,
}

struct PlannedFilemanagerTransfer {
    items: Vec<PlannedTransferItem>,
    dest_folder: String,
}

impl Ops {
    /// Delete drive paths — files or folders alike; a folder takes everything beneath it, which
    /// is why the face confirms before calling. Paths are normalised, exact repeats collapse
    /// into one deletion, the root is refused outright ([`delete_guard`]), and the work rides
    /// [`DELETE_BATCH`]-sized filemanager calls.
    ///
    /// The delete is asynchronous server-side (`async=2` answers a `taskid`): the report says the
    /// drive accepted the deletion, which is the bar the staged-copy cleanup already holds
    /// (live-confirmed — the copy is gone by the time the next listing runs). A refusal of the
    /// one path asked for is the whole command's answer, so it becomes a typed error a script
    /// can branch on; in a batch it is one named row among the rest, so a single vanished path
    /// does not cost the ones that did delete.
    pub async fn delete(&self, account: Option<&str>, paths: &[String]) -> Result<DeleteReport> {
        if let Some(refusal) = delete_guard(paths) {
            return Err(refusal);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;

        let mut targets: Vec<String> = Vec::with_capacity(paths.len());
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            let normalised = drive_path(path);
            if seen.insert(normalised.clone()) {
                targets.push(normalised);
            }
        }

        let mut report = DeleteReport {
            deleted: Vec::new(),
            failures: Vec::new(),
        };
        for batch in targets.chunks(DELETE_BATCH) {
            // The previous async delete (`async=2`) can still be in flight server-side when the
            // next chunk fires, answering `errno 111` either top-level or per item inside `info`.
            // Poll through it with a bounded backoff (2s, 3s, 5s, 5s… up to ~5 minutes total) so
            // large duplicate cleanups wait for the server queue instead of failing every file
            // past the first 100.
            let mut pending: Vec<String> = batch.to_vec();
            let mut waits = 0u32;
            loop {
                let value = self.filemanager_delete(&pending, &account.devuid).await?;
                let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
                if errno == 0 {
                    report.deleted.extend(pending);
                    break;
                }
                if let Some(rows) = delete_items(&value, &pending) {
                    let mut covered = std::collections::HashSet::new();
                    let mut retry = Vec::new();
                    for (path, item_errno) in rows {
                        covered.insert(path.clone());
                        if item_errno == 0 {
                            report.deleted.push(path);
                        } else if item_errno == 111 {
                            retry.push(path);
                        } else {
                            report.failures.push(Failure {
                                path,
                                reason: delete_refusal_reason(item_errno),
                            });
                        }
                    }
                    // A batch the answer named no row for is still part of the answer: retry it if
                    // the whole answer was `111`, otherwise report it rather than leaving those
                    // paths looking deleted.
                    for path in &pending {
                        if !covered.contains(path) {
                            if errno == 111 {
                                retry.push(path.clone());
                            } else {
                                report.failures.push(Failure {
                                    path: path.clone(),
                                    reason: format!(
                                        "filemanager refused the batch (errno {errno}) and named no row for this path"
                                    ),
                                });
                            }
                        }
                    }
                    if !retry.is_empty() {
                        if waits < 60 {
                            waits += 1;
                            let secs = match waits {
                                1 => 2,
                                2 => 3,
                                _ => 5,
                            };
                            tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                            pending = retry;
                            continue;
                        }
                        for path in retry {
                            report.failures.push(Failure {
                                path,
                                reason: delete_refusal_reason(111),
                            });
                        }
                    }
                    break;
                }
                if errno == 111 && waits < 60 {
                    waits += 1;
                    let secs = match waits {
                        1 => 2,
                        2 => 3,
                        _ => 5,
                    };
                    tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
                    continue;
                }
                if targets.len() == 1 {
                    return Err(filemanager_refusal(&value, &pending[0]));
                }
                for path in pending {
                    report.failures.push(Failure {
                        path,
                        // One truth, two answer shapes: a row reads the same whether the refusal
                        // came back partial or for the whole batch.
                        reason: delete_refusal_reason(errno),
                    });
                }
                break;
            }
        }
        // A delete invalidates the folder it took a row out of **and** everything the deleted path
        // contained: a listing of a folder that was just deleted is a picture of something gone. In
        // core rather than in a face, so the CLI's `del` and the window's Delete modal cannot drift.
        let folders: Vec<String> = report
            .deleted
            .iter()
            .map(|path| crate::upload::parent_of(path))
            .collect();
        self.invalidate_write(&account.name, &folders, &report.deleted);
        Ok(report)
    }

    /// Create one drive folder, refusing a path the drive already holds.
    ///
    /// The existence probe is the whole point of this wrapper: `api/create` is not an idempotent
    /// mkdir on this service — asked for a path that exists it answers `errno 0` *and files a
    /// timestamped twin* `<name>_<date>_<time>` beside the original (live-confirmed; see
    /// [`Ops::ensure_drive_dirs`]). So the target is asked about first, on the single-target
    /// `filemetas` route — the one batch size that endpoint answers honestly — and a present
    /// path (file or folder) is a [`TeraBoxError::TargetExists`] before any create call. The
    /// root always exists, so `mkdir /` falls to the same probe without a single request.
    ///
    /// Missing parents are created shallowest first, exactly as a push stages its destination:
    /// whether `api/create` would build them itself is unconfirmed, and the upload flow never
    /// relies on it — [`Ops::ensure_drive_dirs`] is the live-proven path, reused whole.
    pub async fn mkdir(&self, account: Option<&str>, path: &str) -> Result<MkdirReport> {
        let path = drive_path(path);
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        if self.drive_path_exists(&path).await? {
            return Err(TeraBoxError::TargetExists(path));
        }
        // The target and every ancestor, shallowest first, so a child never mkdirs under an
        // absent parent. The root is left out: it exists by definition, and asking `api/create`
        // about it is exactly the kind of call this op exists to avoid.
        let mut chain = Vec::new();
        let mut cur = path.clone();
        while cur != "/" {
            chain.push(cur.clone());
            cur = crate::upload::parent_of(&cur);
        }
        chain.reverse();
        self.ensure_drive_dirs(&chain, &account.devuid).await?;
        // The parent gained a row, and the new folder's own picture — asked for by the existence
        // probe, which is the one thing that proved it was missing — is now a picture of a folder
        // that exists.
        self.invalidate_write(
            &account.name,
            &[crate::upload::parent_of(&path)],
            std::slice::from_ref(&path),
        );
        Ok(MkdirReport { created: path })
    }

    /// Rename one drive path in place — file or folder. `newname` is a bare name: non-empty, no
    /// slashes, not `.` or `..`, validated here before any request so every face gets the same
    /// rule ([`rename_guard`]). The source must exist ([`TeraBoxError::NoSuchPath`] pre-check,
    /// the `share_create` convention) and the name must be free in the same folder
    /// ([`TeraBoxError::TargetExists`]): the service's collision behaviour for rename is
    /// unconfirmed, and it is live-confirmed to ignore `ondup=overwrite` on upload, so a
    /// collision is refused by name rather than gambled on.
    ///
    /// The wire shape is **unconfirmed-live**: `api/filemanager?opera=rename` with an object filelist
    /// `[{"path":…, "newname":…}]`, `async=2`, and the desktop dressing the live-confirmed
    /// delete rides — whether rename sits behind the same verify gate is unconfirmed. Acceptance
    /// is the bar: the `taskid` is answered, not polled (the delete convention).
    pub async fn rename(
        &self,
        account: Option<&str>,
        path: &str,
        newname: &str,
    ) -> Result<RenameReport> {
        let src = drive_path(path);
        if let Some(refusal) = rename_guard(&src, newname) {
            return Err(refusal);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        if !self.drive_path_exists(&src).await? {
            return Err(TeraBoxError::NoSuchPath(src));
        }
        let to = drive_join(&crate::upload::parent_of(&src), newname);
        if self.drive_path_exists(&to).await? {
            return Err(TeraBoxError::TargetExists(to));
        }
        let filelist = serde_json::json!([{"path": src, "newname": newname}]);
        let value = self
            .filemanager_op("rename", &filelist, &account.devuid)
            .await?;
        filemanager_accepted(&value, &src)?;
        // One folder lost a name and gained it back under another spelling; every path under a
        // renamed folder just moved underneath itself.
        self.invalidate_write(
            &account.name,
            &[crate::upload::parent_of(&src)],
            &[src.clone(), to.clone()],
        );
        Ok(RenameReport { from: src, to })
    }

    /// Move one or more drive paths server-side (`api/filemanager?opera=move`, `async=2`).
    ///
    /// Coreutils-style destination resolution (matching [`Ops::copy`]):
    /// - When `dest` is an existing folder, every source is moved inside it keeping its basename.
    /// - When `paths` has a single source and `dest` is not an existing folder, `dest` is treated
    ///   as the full target path: its parent folder must already exist and `dest` must not already
    ///   exist.
    /// - When `paths` has multiple sources, `dest` must be an existing folder.
    ///
    /// Validation is fail-fast: every source existence check, self-nesting guard, and target
    /// collision check completes before any `opera=move` request is sent. Acceptance (`errno 0`)
    /// is the bar, matching [`Ops::copy`] and [`Ops::rename`].
    pub async fn r#move(
        &self,
        account: Option<&str>,
        paths: &[String],
        dest: &str,
    ) -> Result<MoveReport> {
        let (account, plan) = self
            .plan_filemanager_transfer(account, "move", paths, dest)
            .await?;
        self.submit_filemanager_transfer("move", &plan.items, &account.devuid)
            .await?;

        // Both ends of a move changed contents, and what moved is no longer where it was listed
        // from.
        let mut folders: Vec<String> = plan
            .items
            .iter()
            .map(|item| crate::upload::parent_of(&item.from))
            .collect();
        folders.push(plan.dest_folder);
        let mut subtrees: Vec<String> = Vec::with_capacity(plan.items.len() * 2);
        for item in &plan.items {
            subtrees.push(item.from.clone());
            subtrees.push(item.to.clone());
        }
        self.invalidate_write(&account.name, &folders, &subtrees);
        let moved = plan
            .items
            .into_iter()
            .map(|item| MoveItem {
                from: item.from,
                to: item.to,
            })
            .collect();
        Ok(MoveReport { moved })
    }

    /// Copy one or more drive paths server-side (`api/filemanager?opera=copy`, `async=2`).
    ///
    /// Coreutils-style destination resolution (matching [`Ops::r#move`]):
    /// - When `dest` is an existing folder, every source is copied inside it keeping its basename.
    /// - When `paths` has a single source and `dest` is not an existing folder, `dest` is treated
    ///   as the full target path: its parent folder must already exist and `dest` must not already
    ///   exist.
    /// - When `paths` has multiple sources, `dest` must be an existing folder.
    ///
    /// Validation is fail-fast: every source existence check, self-nesting guard, and target
    /// collision check completes before any `opera=copy` request is sent. Acceptance (`errno 0`)
    /// is the bar, matching [`Ops::r#move`] and [`Ops::rename`].
    pub async fn copy(
        &self,
        account: Option<&str>,
        paths: &[String],
        dest: &str,
    ) -> Result<CopyReport> {
        let (account, plan) = self
            .plan_filemanager_transfer(account, "copy", paths, dest)
            .await?;
        self.submit_filemanager_transfer("copy", &plan.items, &account.devuid)
            .await?;

        let targets: Vec<String> = plan.items.iter().map(|item| item.to.clone()).collect();
        // Only the destination folder and new targets changed; the sources stay intact.
        self.invalidate_write(&account.name, &[plan.dest_folder], &targets);
        let copied = plan
            .items
            .into_iter()
            .map(|item| CopyItem {
                from: item.from,
                to: item.to,
            })
            .collect();
        Ok(CopyReport { copied })
    }

    /// Resolve and pre-flight validate a server-side `move` or `copy` batch with coreutils
    /// destination semantics. All checks finish before any `api/filemanager` write is sent.
    async fn plan_filemanager_transfer(
        &self,
        account: Option<&str>,
        verb: &str,
        paths: &[String],
        dest: &str,
    ) -> Result<(ActiveAccount, PlannedFilemanagerTransfer)> {
        if let Some(refusal) = transfer_paths_guard(paths, verb) {
            return Err(refusal);
        }
        let mut sources: Vec<String> = Vec::with_capacity(paths.len());
        let mut seen_src = std::collections::HashSet::new();
        for path in paths {
            let normalised = drive_path(path);
            if seen_src.insert(normalised.clone()) {
                sources.push(normalised);
            }
        }
        let dest = drive_path(dest);
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;

        for src in &sources {
            if !self.drive_path_exists(src).await? {
                return Err(TeraBoxError::NoSuchPath(src.clone()));
            }
        }

        let dest_is_dir = self.drive_dir_exists(&dest).await?;
        let mut items: Vec<PlannedTransferItem> = Vec::with_capacity(sources.len());
        let dest_folder: String;

        if sources.len() > 1 {
            if !dest_is_dir {
                if self.drive_path_exists(&dest).await? {
                    return Err(TeraBoxError::Internal(format!(
                        "{dest}: target is not a folder"
                    )));
                }
                return Err(TeraBoxError::NoSuchPath(dest));
            }
            dest_folder = dest.clone();
            for src in &sources {
                let name = src.rsplit('/').next().unwrap_or_default().to_string();
                let to = drive_join(&dest, &name);
                items.push(PlannedTransferItem {
                    from: src.clone(),
                    dest_dir: dest.clone(),
                    newname: name,
                    to,
                    target_known_free: false,
                });
            }
        } else {
            let src = &sources[0];
            if dest_is_dir {
                let name = src.rsplit('/').next().unwrap_or_default().to_string();
                let to = drive_join(&dest, &name);
                dest_folder = dest.clone();
                items.push(PlannedTransferItem {
                    from: src.clone(),
                    dest_dir: dest.clone(),
                    newname: name,
                    to,
                    target_known_free: false,
                });
            } else {
                if self.drive_path_exists(&dest).await? {
                    return Err(TeraBoxError::TargetExists(dest));
                }
                let parent = crate::upload::parent_of(&dest);
                if !self.drive_dir_exists(&parent).await? {
                    return Err(TeraBoxError::NoSuchPath(parent));
                }
                let name = dest.rsplit('/').next().unwrap_or_default().to_string();
                if name.is_empty() || name == "." || name == ".." {
                    return Err(TeraBoxError::Internal(format!(
                        "{name}: not a valid target name"
                    )));
                }
                dest_folder = parent.clone();
                items.push(PlannedTransferItem {
                    from: src.clone(),
                    dest_dir: parent,
                    newname: name,
                    to: dest.clone(),
                    target_known_free: true,
                });
            }
        }

        let mut seen_targets = std::collections::HashSet::new();
        for item in &items {
            if is_descendant(&item.from, &item.to) {
                return Err(TeraBoxError::Internal(format!(
                    "cannot {verb} {} into itself ({})",
                    item.from, item.to
                )));
            }
            if !seen_targets.insert(item.to.clone()) {
                return Err(TeraBoxError::TargetExists(item.to.clone()));
            }
            if !item.target_known_free && self.drive_path_exists(&item.to).await? {
                return Err(TeraBoxError::TargetExists(item.to.clone()));
            }
        }

        Ok((account, PlannedFilemanagerTransfer { items, dest_folder }))
    }

    async fn submit_filemanager_transfer(
        &self,
        opera: &str,
        items: &[PlannedTransferItem],
        devuid: &str,
    ) -> Result<()> {
        for chunk in items.chunks(DELETE_BATCH) {
            let filelist = serde_json::Value::Array(
                chunk
                    .iter()
                    .map(|item| {
                        serde_json::json!({
                            "path": item.from,
                            "dest": item.dest_dir,
                            "newname": item.newname,
                        })
                    })
                    .collect(),
            );
            let value = self.filemanager_op(opera, &filelist, devuid).await?;
            filemanager_accepted(&value, &chunk[0].from)?;
        }
        Ok(())
    }

    /// Create one share link covering every named drive path, file or folder. The paths are
    /// resolved to their `fs_id`s first — the share write keys by id, not by path — and the
    /// resolution doubles as the existence check: a path the drive does not hold is named in a
    /// [`TeraBoxError::NoSuchPath`] *before* anything is created, so a typo cannot produce a
    /// link that quietly lacks a file.
    ///
    /// Unlike the share *save* route, creation rides a plain session on the web params
    /// (live-confirmed): the verify gate is on taking, not giving.
    pub async fn share_create(
        &self,
        account: Option<&str>,
        paths: &[String],
        create: &ShareCreate,
    ) -> Result<CreatedShare> {
        if paths.is_empty() {
            return Err(TeraBoxError::Internal("nothing named to share".to_string()));
        }
        if let Some(password) = &create.password
            && !share_pwd_ok(password)
        {
            return Err(TeraBoxError::Internal(
                "the access code must be exactly 4 letters or digits".to_string(),
            ));
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;

        let mut targets: Vec<String> = Vec::with_capacity(paths.len());
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            let normalised = drive_path(path);
            if seen.insert(normalised.clone()) {
                targets.push(normalised);
            }
        }
        let ids = self.drive_fs_ids(&targets).await?;
        let missing: Vec<&str> = targets
            .iter()
            .filter(|path| !ids.contains_key(path.as_str()))
            .map(String::as_str)
            .collect();
        if !missing.is_empty() {
            return Err(TeraBoxError::NoSuchPath(missing.join(", ")));
        }
        // The fs_id list follows the path list by position: the two arrays are the same share,
        // and the service pairs them element-wise.
        let fs_ids: Vec<u64> = targets.iter().map(|path| ids[path]).collect();

        let url = with_query(
            self.wire().endpoints.share_pset(),
            &self.wire().endpoints.web_query(),
        );
        let mut form = vec![
            (
                "schannel",
                if create.password.is_some() { "4" } else { "0" }.to_string(),
            ),
            ("channel_list", "[0]".to_string()),
            ("period", create.period.to_string()),
            (
                "path_list",
                serde_json::to_string(&targets).expect("strings"),
            ),
            ("fid_list", serde_json::to_string(&fs_ids).expect("numbers")),
        ];
        // The two shapes are exclusive, exactly as the service's own dialog builds them: a
        // public link says `public=1` and carries no code, a protected one carries the code and
        // no `public`.
        match &create.password {
            Some(pwd) => form.push(("pwd", pwd.clone())),
            None => form.push(("public", "1".to_string())),
        }
        let value = self.wire().post_form(url, form).await?;
        let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
        if errno != 0 {
            let message = text(&value, &["errmsg", "error_msg", "show_msg"])
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| match errno {
                    108 => "the service's content filter refused this share".to_string(),
                    443 => "sharing is withdrawn for this account or content".to_string(),
                    _ => format!("share/pset refused (errno {errno})"),
                });
            return Err(TeraBoxError::Server { errno, message });
        }
        let link = text(&value, &["link"])
            .filter(|l| !l.is_empty())
            .ok_or_else(|| TeraBoxError::Server {
                errno: 0,
                message: "share/pset answered no link".to_string(),
            })?;
        Ok(CreatedShare {
            link,
            shorturl: text(&value, &["shorturl"]).filter(|s| !s.is_empty()),
            shareid: number_lenient(&value, &["shareid"]),
            password: create.password.clone(),
            // `expiretime` is 0 (or absent) on a forever link; only a real timestamp is an expiry.
            expires_at: number_lenient(&value, &["expiretime"]).filter(|t| *t > 0),
        })
    }

    /// Make drive folders that the drive does not hold yet, in one batched existence probe.
    ///
    /// The probe is the fix for a live-confirmed behaviour: `api/create` is not an idempotent
    /// mkdir on this service. Asked for a path the drive already holds, it answers `errno 0` —
    /// and files a fresh `<name>_<YYYYMMDD>_<HHMMSS>` copy beside the original. Tolerating that
    /// answer as "already existed" left every re-run of `put --to upload` stamping a new
    /// timestamped twin of the destination into the drive. So existence is asked first, in
    /// `filemetas` batches, and only the missing folders are created. `paths` must be shallowest
    /// first, so a child never mkdirs under an absent parent.
    pub(super) async fn ensure_drive_dirs(&self, paths: &[String], devuid: &str) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let present = self.staged_listing(paths).await?;
        for path in paths {
            if !present.contains_key(path.as_str()) {
                self.create_drive_dir(path, devuid).await?;
            }
        }
        Ok(())
    }

    /// One folder, probed then created if missing: the single-path shape of
    /// [`Ops::ensure_drive_dirs`], for callers that learn paths one at a time.
    pub(super) async fn ensure_drive_dir(&self, path: &str, devuid: &str) -> Result<()> {
        self.ensure_drive_dirs(std::slice::from_ref(&path.to_string()), devuid)
            .await
    }

    /// Create a drive folder, tolerating the one that already exists (`errno -8`). Every save
    /// is preceded by the existence probe above — this call is what a missing folder earns;
    /// a transfer into it answers a bare `errno 2`.
    pub(super) async fn create_drive_dir(&self, path: &str, devuid: &str) -> Result<()> {
        let mut query = self
            .wire()
            .endpoints
            .desktop_query(devuid, self.vip_param().await);
        query.push(("a", "commit".to_string()));
        let url = with_query(self.wire().endpoints.create(), &query);
        let form = vec![
            ("path", path.to_string()),
            ("isdir", "1".to_string()),
            ("size", "0".to_string()),
            ("method", "post".to_string()),
        ];
        let value = self.wire().post_form(url, form).await?;
        match value.get("errno").and_then(|v| v.as_i64()) {
            Some(0) | Some(-8) | None => Ok(()),
            Some(errno) => {
                let reason = text(&value, &["errmsg", "error_msg", "show_msg", "message"])
                    .filter(|m| !m.is_empty());
                let message = match (errno, reason) {
                    (102, Some(r)) => format!("{path}: {r} (reserved/forbidden path)"),
                    (102, None) => format!("{path}: path is forbidden or reserved"),
                    (_, Some(r)) => format!("{path}: {r}"),
                    (_, None) => format!("{path}: api/create refused"),
                };
                Err(TeraBoxError::Server { errno, message })
            }
        }
    }

    /// Does the drive hold anything at this path — file or folder alike? The single-target
    /// `filemetas` read [`Ops::drive_dir_exists`] uses, minus the folder flag: the rename/move
    /// collision guards must see a file sitting at the destination name too, and `mkdir` must
    /// refuse a file at the asked path rather than ask `api/create` about it (the twin
    /// landmine). Single-target on purpose: a batch with any missing member collapses to
    /// `errno 12` and hides the present paths with it (live-confirmed — see
    /// [`Ops::staged_listing`]), which would read a collision as free name.
    pub(super) async fn drive_path_exists(&self, path: &str) -> Result<bool> {
        if path == "/" {
            return Ok(true); // the root is there by definition; asking only risks a weird answer
        }
        let mut query = self.wire().endpoints.web_query();
        query.push(("target", serde_json::json!([path]).to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.filemetas(), &query)
            .await?;
        // A refusal of the request is not an answer about the path: `architecture.md`, *Errors*.
        if let Some(refusal) = probe_refusal(&value) {
            return Err(refusal);
        }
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
        // An answer about some other path is not an answer about this one.
        if let Some(seen) = text(entry, &["path"])
            && seen != path
        {
            return Ok(false);
        }
        Ok(true)
    }

    /// Does this drive folder exist? A single-path `filemetas` read, the one batch shape the
    /// endpoint answers per item honestly: a missing path comes back `errno -9`, a present one
    /// as a full folder entry (live-confirmed; `"path"` is checked, so an answer about some
    /// other path is not taken as an answer about this one).
    pub(super) async fn drive_dir_exists(&self, dir: &str) -> Result<bool> {
        if dir == "/" {
            return Ok(true); // the root is there by definition; asking only risks a weird answer
        }
        let mut query = self.wire().endpoints.web_query();
        query.push(("target", serde_json::json!([dir]).to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.filemetas(), &query)
            .await?;
        if let Some(refusal) = probe_refusal(&value) {
            return Err(refusal);
        }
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
            && seen != dir
        {
            return Ok(false);
        }
        Ok(number_lenient(entry, &["isdir"]).is_some_and(|flag| flag != 0))
    }

    /// The drive's `fs_id` for each path that exists, asked in `filemetas` batches. Share writes
    /// key by fs_id rather than by path, so creating a link costs one resolution pass first —
    /// which doubles as the existence check: a missing path (item `errno -9`, live-confirmed)
    /// simply does not appear in the map, and the caller decides what an absence means.
    /// Matched back by the reported path, falling back to the request order — the
    /// endpoint answers one info entry per target.
    pub(super) async fn drive_fs_ids(&self, paths: &[String]) -> Result<HashMap<String, u64>> {
        let mut ids = HashMap::new();
        for batch in path_batches(paths, String::as_str) {
            let chunk: Vec<String> = batch.iter().map(|&i| paths[i].clone()).collect();
            let mut query = self.wire().endpoints.web_query();
            query.push(("target", serde_json::to_string(&chunk).expect("strings")));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.filemetas(), &query)
                .await?;
            if let Some(refusal) = probe_refusal(&value) {
                return Err(refusal);
            }
            let Some(items) = value.get("info").and_then(|v| v.as_array()) else {
                continue; // no info at all: nothing resolved in this batch
            };
            for (i, item) in items.iter().enumerate() {
                if item.get("errno").and_then(|v| v.as_i64()) == Some(-9) {
                    continue;
                }
                let path = match item.get("path").and_then(|v| v.as_str()) {
                    Some(p) => p.to_string(),
                    // An answer without a path is matched back by request order — the endpoint
                    // answers one info entry per target.
                    None => match chunk.get(i) {
                        Some(p) => p.clone(),
                        None => continue,
                    },
                };
                if let Some(fs_id) = number_lenient(item, &["fs_id"]) {
                    ids.insert(path, fs_id);
                }
            }
        }
        Ok(ids)
    }

    /// One `api/filemanager` call, dressed the way the gate demands, answering the raw JSON so
    /// the caller can read per-item rows out of a partial refusal. Two live-confirmed facts
    /// (from the delete, the one opera exercised live) shape it: the file manager sits behind
    /// the same verify gate as `share/transfer` (a web-dressed delete answers `errno 450016
    /// "need verify"`), so it carries the desktop common params; and its body key is `filelist`
    /// (a JSON array) with `async=2` — the `target` body answers `errno 2` even when the
    /// dressing is right. Without both, a delete would always fail and leave the drive littered.
    ///
    /// `filelist` is a string array for delete (live-confirmed) and an object array for
    /// rename/move (unconfirmed-live, including whether those operas ride the same verify gate).
    /// `onnest=fail` is the delete's
    /// nested-folder policy, carried by every opera so the dressing stays one shape.
    pub(super) async fn filemanager_op(
        &self,
        opera: &str,
        filelist: &serde_json::Value,
        devuid: &str,
    ) -> Result<serde_json::Value> {
        let mut query = self
            .wire()
            .endpoints
            .desktop_query(devuid, self.vip_param().await);
        query.push(("opera", opera.to_string()));
        query.push(("onnest", "fail".to_string()));
        let url = with_query(self.wire().endpoints.filemanager(), &query);
        let form = vec![
            ("filelist", serde_json::to_string(filelist).expect("json")),
            ("async", "2".to_string()),
        ];
        self.wire().post_form(url, form).await
    }

    /// The delete spelling of [`Ops::filemanager_op`]: a string array of paths. Kept under its
    /// own name because the delete's dressing and body are the live-confirmed template the
    /// other operas borrow — and its callers ([`Ops::delete`], the staged-copy cleanup) read
    /// per-item rows out of the answer.
    pub(super) async fn filemanager_delete(
        &self,
        paths: &[String],
        devuid: &str,
    ) -> Result<serde_json::Value> {
        self.filemanager_op("delete", &serde_json::json!(paths), devuid)
            .await
    }
}

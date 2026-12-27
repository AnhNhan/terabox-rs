use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::*;

/// Which transfer direction a dry-run report describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DryRunDirection {
    Download,
    Upload,
}

/// What a real transfer would do for one planned item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DryRunAction {
    Transfer,
    Skip,
    Collision,
    Overwrite,
}

/// One planned item in a [`DryRunReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DryRunItem {
    pub source: String,
    pub target: String,
    pub bytes: Option<u64>,
    pub action: DryRunAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Plan of what a `get` or `put` would transfer, skip, overwrite, or refuse without moving bytes
/// or mutating local/remote state.
#[derive(Debug, Clone, Serialize)]
pub struct DryRunReport {
    pub direction: DryRunDirection,
    pub source: String,
    pub destination: String,
    pub kind: Kind,
    pub items: Vec<DryRunItem>,
    pub folders_to_create: Vec<String>,
    pub transfer_files: usize,
    pub transfer_bytes: u64,
    pub skipped_files: usize,
    pub skipped_bytes: u64,
    pub collisions: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<Failure>,
}

impl DryRunReport {
    /// True when planning encountered no listing or path errors.
    pub fn complete(&self) -> bool {
        self.failures.is_empty()
    }

    fn record_item(
        &mut self,
        source: String,
        target: String,
        bytes: Option<u64>,
        action: DryRunAction,
        reason: Option<String>,
    ) {
        match action {
            DryRunAction::Transfer | DryRunAction::Overwrite => {
                self.transfer_files += 1;
                self.transfer_bytes += bytes.unwrap_or(0);
            }
            DryRunAction::Skip => {
                self.skipped_files += 1;
                self.skipped_bytes += bytes.unwrap_or(0);
            }
            DryRunAction::Collision => {
                self.collisions += 1;
            }
        }
        self.items.push(DryRunItem {
            source,
            target,
            bytes,
            action,
            reason,
        });
    }
}

/// Decide what a real download would do at `target` without touching disk.
fn classify_local_target(
    target: &Path,
    remote_size: Option<u64>,
    force: bool,
) -> (DryRunAction, Option<u64>, Option<String>) {
    match std::fs::metadata(target) {
        Ok(meta) if meta.is_dir() => (
            DryRunAction::Collision,
            remote_size,
            Some("local path is a directory".to_string()),
        ),
        Ok(meta) if meta.is_file() && force => (
            DryRunAction::Overwrite,
            remote_size,
            Some("local file exists; --force will re-fetch".to_string()),
        ),
        Ok(meta) if meta.is_file() => (
            DryRunAction::Skip,
            Some(meta.len()),
            Some("already on disk".to_string()),
        ),
        _ => (DryRunAction::Transfer, remote_size, None),
    }
}

impl Ops {
    /// Plan a drive or share `get` without minting download links, saving to drive, creating
    /// local directories, or downloading file bytes.
    pub async fn plan_get(
        &self,
        account: Option<&str>,
        source: &str,
        password: Option<&str>,
        fetch: &Fetch,
        cancel: &CancellationToken,
    ) -> Result<DryRunReport> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }

        if source.starts_with("http://") || source.starts_with("https://") {
            return self
                .plan_get_share(account, source, password, fetch, cancel)
                .await;
        }

        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let dir = drive_path(source);

        let (is_dir, single_size) = if dir == "/" {
            (true, None)
        } else {
            let mut query = self.wire().endpoints.web_query();
            query.push(("target", serde_json::json!([dir]).to_string()));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.filemetas(), &query)
                .await?;
            if let Some(refusal) = probe_refusal(&value) {
                return Err(refusal);
            }
            let info = value
                .get("info")
                .and_then(|v| v.as_array())
                .and_then(|items| items.first())
                .ok_or(TeraBoxError::FileGone)?;
            let item_errno = info.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            if item_errno != 0 || errno != 0 {
                return Err(if item_errno == -9 {
                    TeraBoxError::FileGone
                } else {
                    TeraBoxError::Server {
                        errno: if item_errno != 0 { item_errno } else { errno },
                        message: text(&value, &["error_msg", "msg", "message"])
                            .unwrap_or_else(|| format!("{dir}: filemetas refused")),
                    }
                });
            }
            let is_dir = number_lenient(info, &["isdir"]).is_some_and(|n| n != 0);
            let size = number_lenient(info, &["size"]);
            (is_dir, size)
        };

        if !is_dir {
            let name = basename(&dir)
                .ok_or_else(|| TeraBoxError::Internal(format!("{source} names no file")))?;
            let base = self.target_base(fetch, &account)?;
            let target = safe_join(&base, name)?;
            let folders_to_create = if !base.exists() {
                vec![base.display().to_string()]
            } else {
                Vec::new()
            };
            let mut report = DryRunReport {
                direction: DryRunDirection::Download,
                source: dir.clone(),
                destination: base.display().to_string(),
                kind: Kind::File,
                items: Vec::new(),
                folders_to_create,
                transfer_files: 0,
                transfer_bytes: 0,
                skipped_files: 0,
                skipped_bytes: 0,
                collisions: 0,
                failures: Vec::new(),
            };
            let (action, bytes, reason) = classify_local_target(&target, single_size, fetch.force);
            report.record_item(dir, target.display().to_string(), bytes, action, reason);
            return Ok(report);
        }

        if let Some(guard) = folder_guard(&dir, fetch) {
            return Err(guard);
        }

        let base = self.target_base(fetch, &account)?;
        let root = match basename(&dir) {
            Some(name) if dir != "/" => safe_join(&base, name)?,
            _ => base,
        };

        let mut folders_to_create = Vec::new();
        let mut seen_dirs = HashSet::new();
        if !root.exists() {
            let root_str = root.display().to_string();
            if seen_dirs.insert(root_str.clone()) {
                folders_to_create.push(root_str);
            }
        }

        let mut report = DryRunReport {
            direction: DryRunDirection::Download,
            source: dir.clone(),
            destination: root.display().to_string(),
            kind: Kind::Folder,
            items: Vec::new(),
            folders_to_create: Vec::new(),
            transfer_files: 0,
            transfer_bytes: 0,
            skipped_files: 0,
            skipped_bytes: 0,
            collisions: 0,
            failures: Vec::new(),
        };

        let size = crate::drive::page_size();
        let mut queue: VecDeque<(String, usize, usize, Option<String>)> =
            VecDeque::from([(dir.clone(), 0usize, 0usize, None)]);

        while let Some((cur, start, depth, prev_first)) = queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let (entries, error) = tokio::select! {
                _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                res = self.list_page(&cur, start, size) => res,
            };
            if !error.is_empty() {
                report.failures.push(Failure {
                    path: cur,
                    reason: format!("could not be listed{error}"),
                });
                continue;
            }
            if !entries.is_empty()
                && entries.first().map(|e| e.path.as_str()) == prev_first.as_deref()
            {
                report.failures.push(Failure {
                    path: cur,
                    reason: format!(
                        "listing made no progress past offset {start} (the server ignored `start`)"
                    ),
                });
                continue;
            }
            let last_page = entries.len() < size;
            let page_len = entries.len();
            let first_path = entries.first().map(|e| e.path.clone());

            for entry in entries {
                if entry.is_dir {
                    if let Some(relative) = crate::drive::relative_to(&dir, &entry.path)
                        && let Ok(sub_path) = safe_join(&root, &relative)
                        && !sub_path.exists()
                    {
                        let sub_str = sub_path.display().to_string();
                        if seen_dirs.insert(sub_str.clone()) {
                            folders_to_create.push(sub_str);
                        }
                    }
                    if fetch.depth.is_none_or(|max| depth < max) {
                        queue.push_back((entry.path, 0, depth + 1, None));
                    }
                } else {
                    let Some(relative) = crate::drive::relative_to(&dir, &entry.path) else {
                        report.failures.push(Failure {
                            path: entry.path.clone(),
                            reason: format!("refusing unsafe path from server: {}", entry.path),
                        });
                        continue;
                    };
                    let target = match safe_join(&root, &relative) {
                        Ok(t) => t,
                        Err(e) => {
                            report.failures.push(Failure {
                                path: entry.path,
                                reason: e.to_string(),
                            });
                            continue;
                        }
                    };
                    let (action, bytes, reason) =
                        classify_local_target(&target, Some(entry.size), fetch.force);
                    report.record_item(
                        entry.path,
                        target.display().to_string(),
                        bytes,
                        action,
                        reason,
                    );
                }
            }

            if !last_page {
                queue.push_front((cur, start + page_len, depth, first_path));
            }
        }

        report.folders_to_create = folders_to_create;
        Ok(report)
    }

    async fn plan_get_share(
        &self,
        account: Option<&str>,
        source: &str,
        password: Option<&str>,
        fetch: &Fetch,
        cancel: &CancellationToken,
    ) -> Result<DryRunReport> {
        use crate::share::ShareRef;
        let share = ShareRef::parse(source)?.with_password(password);
        self.anonymous_session().await?;
        self.ensure_verified(&share).await?;
        let _meta = self.share_meta(&share).await?;
        let roots = self.share_full_dir(&share, "").await?;
        if roots.is_empty() {
            return Err(TeraBoxError::Server {
                errno: 0,
                message: format!("{}: the share lists no entries", share.code),
            });
        }
        let folderish = roots.len() > 1 || roots.iter().any(|e| e.is_dir);
        if folderish && !fetch.recursive {
            let name = roots
                .first()
                .map(|e| e.name.clone())
                .unwrap_or_else(|| share.code.clone());
            return Err(TeraBoxError::NeedsRecursive(format!("share root {name}/")));
        }

        let account = self.resolve_account(account)?;
        let base = self.target_base(fetch, &account)?;
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let tree = self.share_tree(&share, &roots, fetch.depth).await?;

        let mut folders_to_create = Vec::new();
        let mut seen_dirs = HashSet::new();
        if !base.exists() {
            let base_str = base.display().to_string();
            if seen_dirs.insert(base_str.clone()) {
                folders_to_create.push(base_str);
            }
        }
        for dir in &tree.dirs {
            if let Ok(path) = safe_join(&base, dir)
                && !path.exists()
            {
                let path_str = path.display().to_string();
                if seen_dirs.insert(path_str.clone()) {
                    folders_to_create.push(path_str);
                }
            }
        }

        let mut report = DryRunReport {
            direction: DryRunDirection::Download,
            source: source.to_string(),
            destination: base.display().to_string(),
            kind: if folderish { Kind::Folder } else { Kind::File },
            items: Vec::new(),
            folders_to_create,
            transfer_files: 0,
            transfer_bytes: 0,
            skipped_files: 0,
            skipped_bytes: 0,
            collisions: 0,
            failures: Vec::new(),
        };

        for leaf in tree.files {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let target = match safe_join(&base, &leaf.relative) {
                Ok(t) => t,
                Err(e) => {
                    report.failures.push(Failure {
                        path: leaf.share_path,
                        reason: e.to_string(),
                    });
                    continue;
                }
            };
            let (action, bytes, reason) = classify_local_target(&target, leaf.size, fetch.force);
            report.record_item(
                leaf.share_path,
                target.display().to_string(),
                bytes,
                action,
                reason,
            );
        }

        Ok(report)
    }

    /// Plan a drive `put` without creating folders, opening uploads, or sending file bytes.
    pub async fn plan_put(
        &self,
        account: Option<&str>,
        sources: &[PathBuf],
        put: &Put,
        cancel: &CancellationToken,
    ) -> Result<DryRunReport> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;

        let dir = match put.to.as_deref() {
            Some(explicit) => drive_path(explicit),
            None => "/".to_string(),
        };
        let dir = dir.trim_end_matches('/').to_string();
        let dir = if dir.is_empty() { "/".to_string() } else { dir };

        let put::PutPlan {
            jobs: planned,
            folders,
            failures,
            folder,
        } = put::plan_put(sources, put, &dir)?;
        let kind = if folder { Kind::Folder } else { Kind::File };
        let source_label = match sources {
            [one] => one.display().to_string(),
            many => format!("{} local item(s)", many.len()),
        };

        let mut report = DryRunReport {
            direction: DryRunDirection::Upload,
            source: source_label,
            destination: dir.clone(),
            kind,
            items: Vec::new(),
            folders_to_create: Vec::new(),
            transfer_files: 0,
            transfer_bytes: 0,
            skipped_files: 0,
            skipped_bytes: 0,
            collisions: 0,
            failures,
        };

        if planned.is_empty() && folders.is_empty() {
            return Ok(report);
        }

        if dir != "/" && self.drive_is_file(&dir).await? {
            return Err(TeraBoxError::TargetExists(format!("{dir} is a file")));
        }

        let mut wanted = Vec::with_capacity(folders.len() + 1);
        if dir != "/" {
            wanted.push(dir);
        }
        wanted.extend(folders);
        let existing_dirs = if wanted.is_empty() {
            Default::default()
        } else {
            self.staged_listing(&wanted).await?
        };
        report.folders_to_create = wanted
            .into_iter()
            .filter(|d| !existing_dirs.contains_key(d.as_str()))
            .collect();

        let staged = if planned.is_empty() {
            Default::default()
        } else {
            let paths: Vec<String> = planned.iter().map(|job| job.target.clone()).collect();
            self.staged_listing(&paths).await?
        };

        for job in planned {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let src = job.local.display().to_string();
            if let Some((size, is_dir)) = staged.get(&job.target) {
                if put.force {
                    if *is_dir {
                        report.record_item(
                            src,
                            job.target,
                            Some(job.size),
                            DryRunAction::Collision,
                            Some("drive path is a directory".to_string()),
                        );
                    } else {
                        report.record_item(
                            src,
                            job.target,
                            Some(job.size),
                            DryRunAction::Overwrite,
                            Some(
                                "already in the drive; --force will upload a renamed copy"
                                    .to_string(),
                            ),
                        );
                    }
                } else if !*is_dir && *size == Some(job.size) {
                    report.record_item(
                        src,
                        job.target,
                        Some(job.size),
                        DryRunAction::Skip,
                        Some("already in the drive with same length".to_string()),
                    );
                } else {
                    report.record_item(
                        src,
                        job.target,
                        Some(job.size),
                        DryRunAction::Collision,
                        Some(if *is_dir {
                            "drive path is a directory".to_string()
                        } else {
                            "already in the drive with different bytes; pass --force to upload anyway"
                                .to_string()
                        }),
                    );
                }
            } else {
                report.record_item(
                    src,
                    job.target,
                    Some(job.size),
                    DryRunAction::Transfer,
                    None,
                );
            }
        }

        Ok(report)
    }
}

//! Recycle bin (`trash`) and created-share management (`share list` / `share cancel`).

use std::collections::HashSet;

use super::*;
use crate::wire::with_query;

const TRASH_PAGE_SIZE: u32 = 100;
const SHARE_LIST_PAGE_SIZE: u32 = 100;

/// One item currently in the account's recycle bin (`api/recycle/list`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrashEntry {
    pub fs_id: u64,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_days: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md5: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// What `trash restore` accepted: the restored item IDs and optional server async task ID.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrashRestoreReport {
    pub restored: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// What `trash delete` accepted for permanent removal from the recycle bin.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrashDeleteReport {
    pub deleted: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// What `trash clear` accepted for emptying the recycle bin.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrashClearReport {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<u64>,
}

/// One share link created by the signed-in account (`share/teratransfer/sharelist`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShareRecord {
    pub share_id: u64,
    pub name: String,
    pub link: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    pub expired_days: u64,
    pub expired_type: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    pub file_count: u64,
    pub size: u64,
    pub status: i64,
    pub active: bool,
    pub is_pay_link: bool,
}

/// Paginated share-link inventory for the signed-in account.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShareListReport {
    pub shares: Vec<ShareRecord>,
    pub total: usize,
}

/// What `share cancel` revoked.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShareCancelReport {
    pub cancelled: Vec<u64>,
}

/// Validate recycle-bin item IDs before prompting or calling the server.
pub fn trash_ids_guard(fs_ids: &[u64]) -> Option<TeraBoxError> {
    if fs_ids.is_empty() {
        Some(TeraBoxError::Internal(
            "no recycle bin item IDs specified".to_string(),
        ))
    } else {
        None
    }
}

/// Validate share IDs before prompting or calling the server.
pub fn share_ids_guard(share_ids: &[u64]) -> Option<TeraBoxError> {
    if share_ids.is_empty() {
        Some(TeraBoxError::Internal("no share IDs specified".to_string()))
    } else {
        None
    }
}

fn check_api_errno(value: &serde_json::Value, endpoint: &str) -> Result<()> {
    let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
    if errno == 0 {
        return Ok(());
    }
    if errno == -6 {
        return Err(TeraBoxError::AuthExpired);
    }
    let message = text(value, &["errmsg", "error_msg", "show_msg", "message"])
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format!("{endpoint} refused (errno {errno})"));
    Err(TeraBoxError::Server { errno, message })
}

fn dedup_u64(ids: &[u64]) -> Vec<u64> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if seen.insert(id) {
            out.push(id);
        }
    }
    out
}

fn signed_lenient(value: &serde_json::Value, names: &[&str]) -> Option<i64> {
    names
        .iter()
        .find_map(|n| value.get(*n))
        .and_then(|v| match v {
            serde_json::Value::Number(_) => v.as_i64(),
            serde_json::Value::String(s) => s.parse().ok(),
            _ => None,
        })
}

impl TrashEntry {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let fs_id = number_lenient(value, &["fs_id"])?;
        let name = text(value, &["server_filename", "name"])?;
        let thumbs = value.get("thumbs");
        let thumb = thumbs
            .and_then(|t| text(t, &["url1", "icon", "url2", "url3"]))
            .filter(|s| !s.is_empty());
        let preview = thumbs
            .and_then(|t| text(t, &["url3", "url2", "url1", "icon"]))
            .filter(|s| !s.is_empty());
        let is_dir = number_lenient(value, &["isdir", "is_dir"])
            .map(|n| n != 0)
            .or_else(|| {
                value
                    .get("isdir")
                    .or_else(|| value.get("is_dir"))
                    .and_then(|v| v.as_bool())
            })
            .unwrap_or(false);
        Some(Self {
            fs_id,
            name,
            path: text(value, &["path"]).unwrap_or_default(),
            is_dir,
            size: number_lenient(value, &["size", "fs_size"]).unwrap_or(0),
            deleted_at: number_lenient(value, &["server_mtime", "delete_time", "server_ctime"])
                .filter(|t| *t > 0),
            left_days: number_lenient(value, &["leftTime", "left_time"]),
            md5: text(value, &["md5"]).filter(|s| !s.is_empty()),
            thumb,
            preview,
        })
    }
}

impl ShareRecord {
    fn from_json(value: &serde_json::Value) -> Option<Self> {
        let share_id = number_lenient(value, &["share_id", "shareid"])?;
        let name = text(value, &["name", "title"]).unwrap_or_default();
        let surl = text(value, &["surl", "shorturl", "link"]).unwrap_or_default();
        let link =
            if !surl.is_empty() && !surl.starts_with("http://") && !surl.starts_with("https://") {
                format!("https://www.terabox.com/s/{}", surl.trim_start_matches('/'))
            } else {
                surl
            };
        let password = text(value, &["passwd", "pwd"]).filter(|s| !s.is_empty());
        let created_at = number_lenient(value, &["ctime", "create_time"]).filter(|t| *t > 0);
        let expired_days = number_lenient(value, &["expired_day"]).unwrap_or(0);
        let expired_type = signed_lenient(value, &["expired_type", "expiredType"]).unwrap_or(0);
        let expires_at = if expired_days > 0 {
            created_at.and_then(|c| c.checked_add(expired_days.saturating_mul(86_400)))
        } else {
            None
        };
        let file_count = number_lenient(value, &["file_cnt", "file_count"]).unwrap_or(0);
        let size = number_lenient(value, &["size"]).unwrap_or(0);
        let status = signed_lenient(value, &["status"]).unwrap_or(0);
        let active = status == 0;
        let is_pay_link = value
            .get("is_pay_link")
            .map(|v| {
                v.as_bool()
                    .unwrap_or_else(|| v.as_i64().is_some_and(|n| n != 0))
            })
            .unwrap_or(false);
        Some(Self {
            share_id,
            name,
            link,
            password,
            created_at,
            expired_days,
            expired_type,
            expires_at,
            file_count,
            size,
            status,
            active,
            is_pay_link,
        })
    }
}

impl Ops {
    /// List items in the signed-in account's recycle bin, newest deletions first.
    ///
    /// Live-confirmed quirk: `api/recycle/list` always sets `total: 0` regardless of item count,
    /// so pagination terminates on empty/short pages or a repeated leading `fs_id`.
    pub async fn trash_list(&self, account: Option<&str>, limit: u32) -> Result<Vec<TrashEntry>> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        if limit == 0 {
            return Ok(Vec::new());
        }

        let mut entries = Vec::new();
        let mut seen = HashSet::new();
        let mut page = 1u32;
        let mut prev_first: Option<u64> = None;

        while entries.len() < limit as usize {
            let remaining = (limit as usize - entries.len()) as u32;
            let want = remaining.min(TRASH_PAGE_SIZE);
            let mut query = self.wire().endpoints.web_query();
            query.push(("dir", "/".to_string()));
            query.push(("num", want.to_string()));
            query.push(("page", page.to_string()));
            query.push(("order", "time".to_string()));
            query.push(("desc", "1".to_string()));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.recycle_list(), &query)
                .await?;
            check_api_errno(&value, "api/recycle/list")?;

            let Some(items) = value.get("list").and_then(|v| v.as_array()) else {
                break;
            };
            if items.is_empty() {
                break;
            }
            let raw_len = items.len();
            let first_id = items.first().and_then(|v| number_lenient(v, &["fs_id"]));
            if first_id.is_some() && first_id == prev_first {
                break;
            }
            prev_first = first_id;

            for item in items {
                if let Some(entry) = TrashEntry::from_json(item)
                    && seen.insert(entry.fs_id)
                {
                    entries.push(entry);
                    if entries.len() >= limit as usize {
                        break;
                    }
                }
            }
            if raw_len < want as usize {
                break;
            }
            page += 1;
        }
        Ok(entries)
    }

    /// Restore items from the recycle bin by `fs_id` (`api/recycle/restore`).
    ///
    /// Clears cached folder listings for this profile because restored items reappear at their
    /// original paths across the drive tree.
    pub async fn trash_restore(
        &self,
        account: Option<&str>,
        fs_ids: &[u64],
    ) -> Result<TrashRestoreReport> {
        if let Some(refusal) = trash_ids_guard(fs_ids) {
            return Err(refusal);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let targets = dedup_u64(fs_ids);

        let mut task_id = None;
        for chunk in targets.chunks(DELETE_BATCH) {
            let mut query = self.wire().endpoints.web_query();
            query.push(("bdstoken", String::new()));
            query.push(("async", "1".to_string()));
            let url = with_query(self.wire().endpoints.recycle_restore(), &query);
            let form = vec![("fidlist", serde_json::to_string(chunk).expect("json ids"))];
            let value = self.wire().post_form(url, form).await?;
            check_api_errno(&value, "api/recycle/restore")?;
            if let Some(id) = number_lenient(&value, &["taskid"]) {
                task_id = Some(id);
            }
        }
        self.cache.clear(Some(&account.name));
        Ok(TrashRestoreReport {
            restored: targets,
            task_id,
        })
    }

    /// Permanently delete items from the recycle bin by `fs_id` (`api/recycle/delete`).
    pub async fn trash_delete(
        &self,
        account: Option<&str>,
        fs_ids: &[u64],
    ) -> Result<TrashDeleteReport> {
        if let Some(refusal) = trash_ids_guard(fs_ids) {
            return Err(refusal);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let targets = dedup_u64(fs_ids);

        let mut task_id = None;
        for chunk in targets.chunks(DELETE_BATCH) {
            let mut query = self.wire().endpoints.web_query();
            query.push(("bdstoken", String::new()));
            let url = with_query(self.wire().endpoints.recycle_delete(), &query);
            let form = vec![("fidlist", serde_json::to_string(chunk).expect("json ids"))];
            let value = self.wire().post_form(url, form).await?;
            check_api_errno(&value, "api/recycle/delete")?;
            if let Some(id) = number_lenient(&value, &["taskid"]) {
                task_id = Some(id);
            }
        }
        Ok(TrashDeleteReport {
            deleted: targets,
            task_id,
        })
    }

    /// Empty the signed-in account's recycle bin (`api/recycle/clear`).
    pub async fn trash_clear(&self, account: Option<&str>) -> Result<TrashClearReport> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let mut query = self.wire().endpoints.web_query();
        query.push(("bdstoken", String::new()));
        query.push(("async", "1".to_string()));
        let url = with_query(self.wire().endpoints.recycle_clear(), &query);
        let value = self.wire().post_form(url, Vec::new()).await?;
        check_api_errno(&value, "api/recycle/clear")?;
        Ok(TrashClearReport {
            task_id: number_lenient(&value, &["taskid"]),
        })
    }

    /// List share links created by the signed-in account (`share/teratransfer/sharelist`).
    pub async fn share_list(&self, account: Option<&str>, limit: u32) -> Result<ShareListReport> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        if limit == 0 {
            return Ok(ShareListReport {
                shares: Vec::new(),
                total: 0,
            });
        }

        let mut shares = Vec::new();
        let mut seen = HashSet::new();
        let mut page = 1u32;
        let mut prev_first: Option<u64> = None;
        let mut reported_total: Option<usize> = None;

        while shares.len() < limit as usize {
            let remaining = (limit as usize - shares.len()) as u32;
            let want = remaining.min(SHARE_LIST_PAGE_SIZE);
            let mut query = self.wire().endpoints.web_query();
            query.push(("page", page.to_string()));
            query.push(("page_size", want.to_string()));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.share_record(), &query)
                .await?;
            check_api_errno(&value, "share/teratransfer/sharelist")?;

            let data = value.get("data").unwrap_or(&value);
            if reported_total.is_none() {
                reported_total = number_lenient(data, &["Total", "total"]).map(|n| n as usize);
            }
            let Some(items) = data.get("share_list").and_then(|v| v.as_array()) else {
                break;
            };
            if items.is_empty() {
                break;
            }
            let raw_len = items.len();
            let first_id = items
                .first()
                .and_then(|v| number_lenient(v, &["share_id", "shareid"]));
            if first_id.is_some() && first_id == prev_first {
                break;
            }
            prev_first = first_id;

            for item in items {
                if let Some(record) = ShareRecord::from_json(item)
                    && seen.insert(record.share_id)
                {
                    shares.push(record);
                    if shares.len() >= limit as usize {
                        break;
                    }
                }
            }
            if reported_total.is_some_and(|t| shares.len() >= t) || raw_len < want as usize {
                break;
            }
            page += 1;
        }
        let total = reported_total.unwrap_or(shares.len()).max(shares.len());
        Ok(ShareListReport { shares, total })
    }

    /// Cancel/revoke created share links by `share_id` (`share/cancel`).
    pub async fn share_cancel(
        &self,
        account: Option<&str>,
        share_ids: &[u64],
    ) -> Result<ShareCancelReport> {
        if let Some(refusal) = share_ids_guard(share_ids) {
            return Err(refusal);
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let targets = dedup_u64(share_ids);

        for chunk in targets.chunks(DELETE_BATCH) {
            let mut query = self.wire().endpoints.web_query();
            query.push(("bdstoken", String::new()));
            let url = with_query(self.wire().endpoints.share_cancel(), &query);
            let form = vec![(
                "shareid_list",
                serde_json::to_string(chunk).expect("json ids"),
            )];
            let value = self.wire().post_form(url, form).await?;
            check_api_errno(&value, "share/cancel")?;
        }
        Ok(ShareCancelReport { cancelled: targets })
    }
}

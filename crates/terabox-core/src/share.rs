//! Share links: resolving a pasted URL, reading its metadata, previewing its contents, and the
//! direct per-file download links (`share/download`) that make a share pull need no drive copy.

use futures::StreamExt;
use serde::Serialize;
use serde_json::Value;

use crate::error::{Result, TeraBoxError};
use crate::ops::{Ops, number_lenient, text};
use crate::wire::with_query;

/// A share, identified by the code from `/s/<code>` or `?surl=<code>`. The code keeps its leading
/// `1` because the two endpoints disagree about it: `shorturlinfo` wants it, `share/list` rejects it.
#[derive(Debug, Clone, PartialEq)]
pub struct ShareRef {
    pub code: String,
    /// `?pwd=` for a protected share. A caller-supplied password overrides it
    /// ([`with_password`](Self::with_password)); `share/verify` unlocks the read with whichever
    /// one survives.
    pub password: Option<String>,
}

impl ShareRef {
    /// Accepts the share path form, the `surl=` query form, and any mirror domain. A bare code is
    /// accepted too, so a link copied out of a message works without its host.
    pub fn parse(link: &str) -> Result<Self> {
        let no_frag = link.split('#').next().unwrap_or(link);
        let password = url::Url::parse(no_frag)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k.eq_ignore_ascii_case("pwd"))
                    .map(|(_, v)| v.to_string())
            })
            .or_else(|| {
                let (_, q) = no_frag.split_once('?')?;
                q.split('&')
                    .find_map(|pair| pair.strip_prefix("pwd="))
                    .map(str::to_string)
            });
        let code = code_of(no_frag)?;
        Ok(Self { code, password })
    }

    /// A caller-supplied password — a CLI flag, a UI field — beats the link's own `?pwd=`: the
    /// embedded one may be stale, and a human typing a fresh one means it. `None` keeps whatever
    /// the link carried, and so does a blank override: an empty flag value is "nothing typed",
    /// not "erase the link's password". The override is stored trimmed because the verify form
    /// body is trimmed anyway.
    pub fn with_password(mut self, password: Option<&str>) -> Self {
        if let Some(pwd) = password.map(str::trim).filter(|p| !p.is_empty()) {
            self.password = Some(pwd.to_string());
        }
        self
    }

    /// The form `share/list` expects: the code without its leading `1`.
    fn list_code(&self) -> &str {
        self.code.strip_prefix('1').unwrap_or(&self.code)
    }
}

fn code_of(link: &str) -> Result<String> {
    if let Some((_, rest)) = link.split_once("/s/") {
        let segment = rest.split(['?', '/']).next().unwrap_or(rest);
        if !segment.is_empty() {
            return Ok(segment.to_string());
        }
    }
    if let Some((_, query)) = link.split_once('?') {
        for pair in query.split('&') {
            if let Some(value) = pair.strip_prefix("surl=")
                && !value.is_empty()
            {
                // The `surl` query form is the code *without* its leading `1` — the site's own
                // share page pairs `?surl=5STm…` with `/s/15STm…`. `code` keeps the leading `1`
                // by contract (`shorturlinfo` wants it), so it is restored here. Sending the
                // bare value answers `errno 2`, which used to slip through as an empty meta.
                return Ok(format!("1{value}"));
            }
        }
    }
    let bare = link.trim_matches('/');
    if !bare.is_empty() && !bare.contains('/') && !bare.contains('.') {
        return Ok(bare.to_string());
    }
    Err(TeraBoxError::Internal(format!(
        "no share code found in {link}"
    )))
}

/// One item in a share. `children` is the preview this listing fetched, not the whole folder:
/// `truncated` says whether the folder holds more than `per_dir` showed.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ShareEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub mtime: Option<u64>,
    /// The share's own id for this file. `share/transfer` saves by it, so a download is impossible
    /// without it — which is why a listing that stops reporting it fails the download rather than
    /// silently skipping the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fs_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<ShareEntry>,
    #[serde(default)]
    pub truncated: bool,
    /// The request budget ran out before this folder was read. Reported, not left looking like an
    /// empty directory.
    #[serde(default)]
    pub unexpanded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumb: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// What `shorturlinfo` says about the share itself.
#[derive(Debug, Clone, Default)]
pub(crate) struct ShareMeta {
    title: Option<String>,
    file_count: Option<u64>,
    created_at: Option<u64>,
    expires_at: Option<u64>,
    /// The pair `share/download` demands, when this fetch happened to carry one (the field is
    /// present on most, but not every, answer — see [`ShareLinks::refresh_sign`]).
    sign: Option<String>,
    timestamp: Option<String>,
}

/// Rolled-up file count, folder count, total bytes, and whether every folder in the
/// subtree was expanded to completeness (no `truncated` or `unexpanded` directories).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ShareTally {
    pub files: usize,
    pub folders: usize,
    pub total_bytes: u64,
    pub complete: bool,
}

impl ShareEntry {
    /// Roll up file count, folder count, total bytes, and expansion completeness for this entry.
    pub fn tally(&self) -> ShareTally {
        if !self.is_dir {
            return ShareTally {
                files: 1,
                folders: 0,
                total_bytes: self.size.unwrap_or(0),
                complete: true,
            };
        }
        let sub = Self::tally_slice(&self.children);
        ShareTally {
            files: sub.files,
            folders: sub.folders + 1,
            total_bytes: sub.total_bytes,
            complete: !self.truncated && !self.unexpanded && sub.complete,
        }
    }

    /// Roll up file count, folder count, total bytes, and completeness across a slice of entries.
    pub fn tally_slice(entries: &[ShareEntry]) -> ShareTally {
        let mut out = ShareTally {
            files: 0,
            folders: 0,
            total_bytes: 0,
            complete: true,
        };
        for entry in entries {
            let t = entry.tally();
            out.files += t.files;
            out.folders += t.folders;
            out.total_bytes = out.total_bytes.saturating_add(t.total_bytes);
            out.complete &= t.complete;
        }
        out
    }
}

/// Share metadata plus the previewed tree.
#[derive(Debug, Clone, Serialize)]
pub struct ShareInfo {
    pub code: String,
    pub title: Option<String>,
    pub file_count: Option<u64>,
    pub total_bytes: u64,
    pub files_seen: usize,
    pub folders_seen: usize,
    pub complete: bool,
    pub created_at: Option<u64>,
    /// Set only when the share carries an expiry. The CLI leads with it, because a link that is
    /// about to vanish changes what the user does next.
    pub expires_at: Option<u64>,
    pub entries: Vec<ShareEntry>,
}

/// What a dead share looks like on the wire. The codes are the desktop app's own table — 116
/// "cancelled/does not exist", 117 "sharing expired", 2131 "sharing has been deleted", 6020
/// "link expired" — plus the pair a live withdrawn share answered with: `share/list` said 2130
/// and `shorturlinfo` said -3 while still returning metadata with `fcount:0`. Without this map a
/// dead link surfaces as an "unmapped server response" out of the ids parse, which reads like a
/// client bug instead of what it is: the link is gone.
fn dead_share(value: &Value) -> Option<TeraBoxError> {
    match value.get("errno").and_then(|v| v.as_i64())? {
        -3 | 4 | 116 | 2130 | 2131 => Some(TeraBoxError::ShareRemoved),
        117 | 6020 => Some(TeraBoxError::ShareExpired),
        105 => Some(TeraBoxError::ShareLinkInvalid),
        _ => None,
    }
}

/// A `share/list` answer that is not a listing. Dead-share codes map to the taxonomy; any
/// other nonzero errno becomes a named refusal. Without this a refused listing parses as an
/// empty directory and a save walk silently transfers nothing — the live-confirmed failure
/// mode of the web-style params on subdirectories (`errno 4000020`).
fn list_refusal(value: &Value) -> Option<TeraBoxError> {
    let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
    if errno == 0 {
        return None;
    }
    dead_share(value).or_else(|| {
        Some(TeraBoxError::Server {
            errno,
            message: format!("share/list refused (errno {errno})"),
        })
    })
}

/// Validate a single filename component received from an untrusted share or drive listing.
/// Rejects empty strings, `.`, `..`, path separators (`/`, `\`), and NUL bytes.
pub(crate) fn sanitize_entry_name(name: &str) -> Option<&str> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    Some(name)
}

fn entries_from(value: &Value) -> Vec<ShareEntry> {
    value
        .get("list")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = text(item, &["server_filename", "filename", "name"])?;
                    if sanitize_entry_name(&name).is_none() {
                        tracing::warn!(name = %name, "skipping share entry with unsafe filename");
                        return None;
                    }
                    let thumbs = item.get("thumbs");
                    let thumb = thumbs
                        .and_then(|t| text(t, &["url1", "icon", "url2", "url3"]))
                        .filter(|s| !s.is_empty());
                    let preview = thumbs
                        .and_then(|t| text(t, &["url3", "url2", "url1", "icon"]))
                        .filter(|s| !s.is_empty());
                    Some(ShareEntry {
                        name,
                        path: text(item, &["path"]).unwrap_or_default(),
                        is_dir: number_lenient(item, &["isdir"]).is_some_and(|n| n != 0)
                            || item.get("isdir").and_then(|v| v.as_bool()).unwrap_or(false),
                        size: number_lenient(item, &["size", "fs_size"]),
                        fs_id: number_lenient(item, &["fs_id"]),
                        mtime: number_lenient(item, &["server_mtime", "local_mtime", "mtime"]),
                        thumb,
                        preview,
                        ..Default::default()
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Folders expanded at once. The share endpoints are latency-bound, not bandwidth-bound, and a
/// 20-folder share ran 120s sequential; eight in flight brings that to seconds without turning the
/// listing into a flood.
const CONCURRENCY: usize = 8;

impl Ops {
    /// [`share_ls_with_password`](Self::share_ls_with_password) with no caller password: the
    /// link's own `?pwd=` is the only one in play.
    pub async fn share_ls(
        &self,
        link: &str,
        per_dir: u32,
        depth: u32,
        max_requests: u32,
    ) -> Result<ShareInfo> {
        self.share_ls_with_password(link, None, per_dir, depth, max_requests)
            .await
    }

    /// Read a share: its metadata, every root entry, and a preview inside each folder.
    ///
    /// `depth` counts folder levels expanded below the root, `per_dir` caps each preview, and
    /// `max_requests` caps the whole listing so a wide share cannot hammer the API (or trip its
    /// abuse checks) on one command. `password` overrides the link's embedded `?pwd=`.
    pub async fn share_ls_with_password(
        &self,
        link: &str,
        password: Option<&str>,
        per_dir: u32,
        depth: u32,
        max_requests: u32,
    ) -> Result<ShareInfo> {
        let share = ShareRef::parse(link)?.with_password(password);
        self.anonymous_session().await?;
        self.ensure_verified(&share).await?;

        let meta = self.share_meta(&share).await?;
        let mut entries = self.share_page(&share, "", true).await?;
        self.expand_levels(&share, &mut entries, per_dir, depth, max_requests)
            .await?;

        let tally = ShareEntry::tally_slice(&entries);
        let complete = tally.complete && entries.len() < 2000;
        Ok(ShareInfo {
            code: share.code,
            title: meta.title,
            file_count: meta.file_count,
            total_bytes: tally.total_bytes,
            files_seen: tally.files,
            folders_seen: tally.folders,
            complete,
            created_at: meta.created_at,
            expires_at: meta.expires_at,
            entries,
        })
    }

    /// Walk every directory in a share link to compute exact total file count, folder count, and
    /// byte size without downloading any files.
    pub async fn share_count_with_password(
        &self,
        link: &str,
        password: Option<&str>,
    ) -> Result<ShareTally> {
        let share = ShareRef::parse(link)?.with_password(password);
        self.anonymous_session().await?;
        self.ensure_verified(&share).await?;
        let roots = self.share_full_dir(&share, "").await?;
        let tree = self.share_tree(&share, &roots, None).await?;
        Ok(ShareTally {
            files: tree.files.len(),
            folders: tree.dirs.len(),
            total_bytes: tree.files.iter().map(|f| f.size.unwrap_or(0)).sum(),
            complete: true,
        })
    }

    /// Breadth-first expansion, so the request budget is spent on the widest part of the tree first
    /// and folders left unexpanded are named rather than silently missing. Doing this recursively
    /// would need mutable borrows of nested `Vec`s across `await`s; a flat level of paths has no
    /// such problem.
    async fn expand_levels(
        &self,
        share: &ShareRef,
        entries: &mut [ShareEntry],
        per_dir: u32,
        depth: u32,
        mut budget: u32,
    ) -> Result<()> {
        let mut frontier: Vec<String> = entries
            .iter()
            .filter(|e| e.is_dir)
            .map(|e| e.path.clone())
            .collect();

        for _ in 0..depth {
            if frontier.is_empty() {
                break;
            }
            if budget == 0 {
                // Same rule as a partial batch: a folder we never read is reported, not left
                // rendering as an empty one.
                for skipped in &frontier {
                    mark_unexpanded(entries, skipped);
                }
                break;
            }
            let batch: Vec<String> = frontier
                .drain(..(frontier.len().min(budget as usize)))
                .collect();
            let batch_len = batch.len();
            for skipped in &frontier {
                mark_unexpanded(entries, skipped);
            }
            budget = budget.saturating_sub(batch.len() as u32);

            // Own the batch paths (`into_iter`, not `iter`): a closure taking `&String` and
            // returning an `async move` block, fed to `buffer_unordered`, trips rustc's
            // lifetime-generalization limit (rust-lang/rust#104382) whenever this future is
            // isolated — boxed as a `dyn Future` or spawned, as the MCP face does. Owning the
            // items makes the closure take `String`, which generalizes; the listing is unchanged.
            let fetched = futures::stream::iter(batch.into_iter().map(|path| async move {
                let result = self.fetch_dir(share, &path, per_dir).await;
                (path, result)
            }))
            .buffer_unordered(CONCURRENCY)
            .collect::<Vec<(String, Result<Vec<ShareEntry>>)>>()
            .await;

            let mut next: Vec<String> = Vec::new();
            let mut failures = 0usize;
            let mut first_error = None;
            for (path, result) in fetched {
                match result {
                    Ok(children) => {
                        next.extend(children.iter().filter(|e| e.is_dir).map(|e| e.path.clone()));
                        attach(entries, &path, children, per_dir);
                    }
                    // One folder failing must not discard the folders that answered. It is reported
                    // as unexpanded; only a batch where everything failed is treated as a real error
                    // (a withdrawn share should not read as "all these folders are unlisted").
                    Err(e) => {
                        failures += 1;
                        first_error.get_or_insert(e);
                        mark_unexpanded(entries, &path);
                    }
                }
            }
            if failures == batch_len {
                return Err(first_error.unwrap_or_else(|| {
                    TeraBoxError::Internal("share listing failed".to_string())
                }));
            }
            frontier = next;
        }
        Ok(())
    }

    /// Query dressing for `share/list`: the desktop common params. The web-style params
    /// (`app_id`/`channel=dubox`/`web=1`/`clienttype=0`) are refused on `dir=` subdirectory
    /// listings with `errno 4000020` (live-confirmed); the desktop set lists root and
    /// subdirectories alike, anonymously or signed in.
    async fn list_query(&self) -> Result<Vec<(&'static str, String)>> {
        // Reading a link is anonymous work even on a machine that has accounts, so it presents the
        // install's device identity and never a profile's — and `vip=0`, because no session is
        // loaded to ask about a tier (the server ignores the field for entitlements anyway).
        let devuid = self.install_devuid()?;
        Ok(self.wire().endpoints.desktop_query(&devuid, 0))
    }

    async fn fetch_dir(
        &self,
        share: &ShareRef,
        path: &str,
        per_dir: u32,
    ) -> Result<Vec<ShareEntry>> {
        let mut query = self.list_query().await?;
        query.push(("shorturl", share.list_code().to_string()));
        query.push(("dir", path.to_string()));
        query.push(("by", "name".to_string()));
        query.push(("order", "asc".to_string()));
        query.push(("num", per_dir.to_string()));
        query.push(("page", "1".to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.share_list(), &query)
            .await?;
        if let Some(refusal) = list_refusal(&value) {
            return Err(refusal);
        }
        Ok(entries_from(&value))
    }
}

fn find_dir_mut<'a>(entries: &'a mut [ShareEntry], path: &str) -> Option<&'a mut ShareEntry> {
    for entry in entries.iter_mut() {
        if entry.path == path {
            return Some(entry);
        }
        if entry.is_dir
            && let Some(found) = find_dir_mut(&mut entry.children, path)
        {
            return Some(found);
        }
    }
    None
}

/// Replace a folder's children, found by its drive path. Paths are unique per share, and matching
/// on them keeps this pass independent of how the tree is nested.
fn attach(entries: &mut [ShareEntry], path: &str, children: Vec<ShareEntry>, per_dir: u32) -> bool {
    let Some(entry) = find_dir_mut(entries, path) else {
        return false;
    };
    // A full preview means "there may be more": the server returned exactly what we asked for, so
    // the folder is at least that wide. An empty or short folder is fully shown.
    entry.truncated = per_dir > 0 && children.len() as u32 >= per_dir;
    entry.children = children;
    true
}

fn mark_unexpanded(entries: &mut [ShareEntry], path: &str) -> bool {
    let Some(entry) = find_dir_mut(entries, path) else {
        return false;
    };
    entry.unexpanded = true;
    true
}

impl Ops {
    /// A protected share opens with `share/verify` before any read: the unlock cookie it sets is
    /// what lets `shorturlinfo` and `share/list` answer the contents instead of a refusal. Runs
    /// after `anonymous_session` — verify wants the `browserid` cookie on the wire too — and
    /// before `share_meta`. A link without a password costs no call.
    ///
    /// The endpoint shape is unconfirmed-live from here.
    pub(crate) async fn ensure_verified(&self, share: &ShareRef) -> Result<()> {
        let Some(pwd) = share
            .password
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return Ok(());
        };
        let mut query = self.wire().endpoints.web_query();
        // `surl` here is the `share/list` spelling — without the leading `1` — not the
        // `shorturlinfo` one.
        query.push(("surl", share.list_code().to_string()));
        let url = with_query(self.wire().endpoints.share_verify(), &query);
        let value = self
            .wire()
            .post_form(url, vec![("pwd", pwd.to_string())])
            .await?;
        match value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0) {
            0 => {
                // The jar already absorbed verify's Set-Cookie — that ticket is the primary
                // unlock. `BDCLND` is the Baidu-lineage name for the same ticket, unconfirmed on
                // TeraBox; seeding it explicitly is harmless if the name turns out wrong here.
                if let Some(randsk) = text(&value, &["randsk"]).filter(|s| !s.is_empty()) {
                    let encoded: String =
                        url::form_urlencoded::byte_serialize(randsk.as_bytes()).collect();
                    self.wire().seed(&std::collections::BTreeMap::from([(
                        "BDCLND".to_string(),
                        encoded,
                    )]));
                }
                Ok(())
            }
            -12 | -9 => Err(TeraBoxError::SharePasswordWrong),
            -62 => {
                // The share-password image captcha cannot be answered headlessly yet. The
                // variant is payload-less (the login flow shares it and the binary renders it
                // bare), so the naming rides the log — ERROR is on by default — rather than a
                // new error kind: this is the same "a challenge we could not clear" class.
                tracing::error!(
                    "share/verify demands the share-password image captcha \
                     (api/getcaptcha?prod=shareverify); it cannot be answered headlessly yet"
                );
                Err(TeraBoxError::ChallengeUnresolvable)
            }
            errno => Err(TeraBoxError::Server {
                errno,
                message: format!("{}: share/verify refused", share.code),
            }),
        }
    }

    /// Shares are readable without signing in, but `shorturlinfo` insists on a `browserid` cookie and
    /// answers `errno 400210` without one — which looks like a bad link. A random value is minted
    /// for it; doing so keeps the read anonymous while clearing any prior account or share cookies.
    pub(crate) async fn anonymous_session(&self) -> Result<()> {
        let browserid = self.wire().cookie("browserid");
        self.wire().clear_cookies();
        let id = match browserid {
            Some(id) => id,
            None => {
                let mut bytes = [0u8; 44];
                getrandom::fill(&mut bytes).map_err(|e| TeraBoxError::Internal(e.to_string()))?;
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
            }
        };
        self.wire().seed(&std::collections::BTreeMap::from([(
            "browserid".to_string(),
            id,
        )]));
        Ok(())
    }

    pub(crate) async fn share_meta(&self, share: &ShareRef) -> Result<ShareMeta> {
        let mut query = self.wire().endpoints.web_query();
        query.push(("shorturl", share.code.clone()));
        query.push(("root", "1".to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.shorturlinfo(), &query)
            .await?;
        // A dead share still answers with full-looking metadata (`longurl` and all) next to
        // `errno:-3, fcount:0` — the errno is the verdict, and it is checked before any field is
        // trusted. Any other nonzero errno is a refusal, named: an empty-meta pass-through once
        // hid a malformed `shorturl` for weeks.
        if let Some(gone) = dead_share(&value) {
            return Err(gone);
        }
        if let Some(errno) = value
            .get("errno")
            .and_then(|v| v.as_i64())
            .filter(|e| *e != 0)
        {
            // A protected share asked without its unlock ticket answers `errno -9` here (the
            // same spelling `share/verify` uses for a wrong password), so it is the password
            // that is missing, not a protocol surprise.
            if errno == -9 {
                return Err(TeraBoxError::SharePasswordWrong);
            }
            return Err(TeraBoxError::Server {
                errno,
                message: format!("{}: shorturlinfo refused", share.code),
            });
        }
        let created_at = number_lenient(&value, &["ctime", "server_ctime"]);
        let days = number_lenient(&value, &["expire_days"]).unwrap_or_default();
        Ok(ShareMeta {
            title: text(&value, &["title", "filename", "server_filename"]),
            file_count: number_lenient(&value, &["fcount"]),
            created_at,
            expires_at: match (created_at, days) {
                (Some(at), 1..=u64::MAX) => {
                    days.checked_mul(86_400).and_then(|d| at.checked_add(d))
                }
                _ => None,
            },
            sign: text(&value, &["sign"]).filter(|s| !s.is_empty()),
            timestamp: number_lenient(&value, &["timestamp"]).map(|t| t.to_string()),
        })
    }

    /// Root contents (`root=1`, wide page) or one folder inside the share (`dir=<path>`).
    pub(crate) async fn share_page(
        &self,
        share: &ShareRef,
        dir: &str,
        root: bool,
    ) -> Result<Vec<ShareEntry>> {
        let mut query = self.list_query().await?;
        query.push(("shorturl", share.list_code().to_string()));
        query.push(("by", "name".to_string()));
        query.push(("order", "asc".to_string()));
        query.push(("num", if root { "2000".into() } else { "200".into() }));
        query.push(("page", "1".to_string()));
        if root {
            query.push(("root", "1".to_string()));
        } else {
            query.push(("dir", dir.to_string()));
        }
        let value = self
            .wire()
            .get_json(self.wire().endpoints.share_list(), &query)
            .await?;
        if let Some(refusal) = list_refusal(&value) {
            return Err(refusal);
        }
        Ok(entries_from(&value))
    }

    /// One directory of the share, paginated to completeness — every entry, not a preview.
    /// `dir` empty means the share root. The save walk needs the whole truth because every file
    /// it misses is a file the download silently lacks; the page cap is the server's own 200.
    pub(crate) async fn share_full_dir(
        &self,
        share: &ShareRef,
        dir: &str,
    ) -> Result<Vec<ShareEntry>> {
        const PAGE: u32 = 200;
        // A valve against a server that never returns a short page: 100k entries in one folder
        // is past any real share, and spinning forever is worse than a named stop.
        const MAX_PAGES: u32 = 500;
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let mut query = self.list_query().await?;
            query.push(("shorturl", share.list_code().to_string()));
            query.push(("by", "name".to_string()));
            query.push(("order", "asc".to_string()));
            query.push(("num", PAGE.to_string()));
            query.push(("page", page.to_string()));
            if dir.is_empty() {
                query.push(("root", "1".to_string()));
            } else {
                query.push(("dir", dir.to_string()));
            }
            let value = self
                .wire()
                .get_json(self.wire().endpoints.share_list(), &query)
                .await?;
            if let Some(refusal) = list_refusal(&value) {
                return Err(refusal);
            }
            let entries = entries_from(&value);
            let short = entries.len() < PAGE as usize;
            all.extend(entries);
            if short {
                return Ok(all);
            }
        }
        Err(TeraBoxError::Server {
            errno: 0,
            message: format!("{}: directory {dir} kept filling pages", share.code),
        })
    }

    /// The ids every share write operation keys by, read from the anonymous root listing — the
    /// same call `link` already makes, keeping a pair it has no use for. Today's service
    /// spells the pair `share_id`/`uk` at the top level of that response (live-confirmed, and
    /// `share/init` turned out to be a 404 page on this host); the pair also appears inside
    /// `longurl`, so both spellings are read rather than betting on one.
    pub(crate) async fn share_ids(&self, share: &ShareRef) -> Result<ShareIds> {
        let mut query = self.list_query().await?;
        query.push(("shorturl", share.list_code().to_string()));
        query.push(("by", "name".to_string()));
        query.push(("order", "asc".to_string()));
        query.push(("num", "2000".to_string()));
        query.push(("page", "1".to_string()));
        query.push(("root", "1".to_string()));
        let value = self
            .wire()
            .get_json(self.wire().endpoints.share_list(), &query)
            .await?;
        if let Some(refusal) = list_refusal(&value) {
            return Err(refusal);
        }
        ids_from(&value).ok_or_else(|| TeraBoxError::Server {
            errno: number_lenient(&value, &["errno"]).unwrap_or(0) as i64,
            message: format!(
                "{}: no share ids (share/init and longurl both silent)",
                share.code
            ),
        })
    }
}

/// One downloadable file of a share, with the local relative path it should land at.
#[derive(Clone)]
pub(crate) struct ShareLeaf {
    /// Path within the share, for naming a failure.
    pub share_path: String,
    /// Path under the destination directory, mirroring the share's own tree.
    pub relative: String,
    pub fs_id: u64,
    pub size: Option<u64>,
}

/// A whole share flattened to its files (and the folders to create for them), so the puller can
/// treat a share exactly like a drive folder. Built by walking every directory to its leaves.
pub(crate) struct ShareTree {
    /// Folders to create under the destination, relative paths, parents before children.
    pub dirs: Vec<String>,
    pub files: Vec<ShareLeaf>,
}

impl Ops {
    /// Walk the whole share breadth-first into a flat tree. `roots` is the already-fetched root
    /// listing (the guard pass has it); every subdirectory is read in full via [`share_full_dir`].
    /// `depth` bounds descent exactly as the drive walk does: `None` is all the way down.
    pub(crate) async fn share_tree(
        &self,
        share: &ShareRef,
        roots: &[ShareEntry],
        depth: Option<usize>,
    ) -> Result<ShareTree> {
        let mut dirs = Vec::new();
        let mut files = Vec::new();
        // (entries, relative dir, depth) — the relative dir is "" at the share root.
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((roots.to_vec(), String::new(), 0usize));
        while let Some((entries, rel, level)) = queue.pop_front() {
            for entry in entries {
                let Some(safe_name) = sanitize_entry_name(&entry.name) else {
                    return Err(TeraBoxError::Storage(format!(
                        "{}: refusing unsafe entry name in share: {}",
                        share.code, entry.name
                    )));
                };
                let child_rel = if rel.is_empty() {
                    safe_name.to_string()
                } else {
                    format!("{rel}/{safe_name}")
                };
                if entry.is_dir {
                    dirs.push(child_rel.clone());
                    if depth.is_none_or(|max| level < max) {
                        let children = self.share_full_dir(share, &entry.path).await?;
                        queue.push_back((children, child_rel, level + 1));
                    }
                } else {
                    let fs_id = entry.fs_id.ok_or_else(|| TeraBoxError::Server {
                        errno: 0,
                        message: format!(
                            "{}: the share listing stopped reporting fs_id for {}",
                            share.code, entry.name
                        ),
                    })?;
                    files.push(ShareLeaf {
                        share_path: entry.path.clone(),
                        relative: child_rel,
                        fs_id,
                        size: entry.size,
                    });
                }
            }
        }
        Ok(ShareTree { dirs, files })
    }
}

/// A direct per-file share download link, the route that needs no save-to-drive.
///
/// `share/download` wants a `sign`/`timestamp` pair from `shorturlinfo` and the desktop common
/// params; it answers a self-signed `dlink` (~600 s) or `errno 112` when the sign went stale.
/// This holds the current sign, refreshing it on demand and on a 112, so a caller can pull a
/// whole tree with one handle. One file per call by design: a multi-fid ask answers a ZIP bundle
/// rather than per-file links, which would defeat resume, spans, and per-file progress.
///
/// `&self` with the sign behind interior mutability so a *window* of these can mint at once: the
/// lock covers reading and replacing the pair, never the network call. Why intake has to be
/// concurrent is *Intake never sets the ceiling* in architecture.md.
pub(crate) struct ShareLinks<'a> {
    ops: &'a Ops,
    share: &'a ShareRef,
    ids: &'a ShareIds,
    sign: tokio::sync::Mutex<Sign>,
    /// The resolved profile's device id: the desktop dressing on `share/download` has to be the same
    /// account's as the session on the wire, or the direct route presents one account's cookies with
    /// another's identity.
    devuid: String,
}

/// The `sign`/`timestamp` pair, and the bookkeeping that keeps a burst of rejections from
/// stampeding `shorturlinfo`.
#[derive(Default)]
struct Sign {
    /// The pair to sign with, or `None` until one has been fetched.
    pair: Option<(String, String)>,
    /// Bumped on every replacement, so a caller can tell whether the pair it minted with is still
    /// the current one.
    generation: u64,
}

impl<'a> ShareLinks<'a> {
    /// How many times one refresh will ask `shorturlinfo` for a pair it has yet to be given.
    const MAX_REFRESH: u32 = 5;

    pub(crate) fn new(
        ops: &'a Ops,
        share: &'a ShareRef,
        ids: &'a ShareIds,
        meta: &ShareMeta,
        devuid: &str,
    ) -> Self {
        Self {
            ops,
            share,
            ids,
            sign: tokio::sync::Mutex::new(Sign {
                pair: meta.sign.clone().zip(meta.timestamp.clone()),
                generation: 0,
            }),
            devuid: devuid.to_string(),
        }
    }

    /// The download link for one file, refreshing the sign if it is missing or was rejected.
    ///
    /// Concurrent with itself by contract: any number of these may be in flight on one handle,
    /// sharing one sign, and each refreshes at most once.
    pub(crate) async fn dlink(&self, leaf: &ShareLeaf) -> Result<String> {
        let mut refreshed = false;
        loop {
            let (pair, generation) = self.current_pair().await?;
            let value = self.download_one(leaf.fs_id, &pair).await?;
            let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            match errno {
                0 => {
                    let link = text(&value, &["dlink"])
                        .filter(|l| !l.is_empty())
                        .ok_or_else(|| TeraBoxError::Server {
                            errno: 0,
                            message: format!(
                                "{}: share/download answered no dlink",
                                leaf.share_path
                            ),
                        })?;
                    return Ok(link);
                }
                // The sign aged out between calls; get a fresh one and replay. Once per file: if a
                // brand-new pair is refused too, the server is not going to hand a usable one, and
                // a second ask per file would only slow a run that is about to fail anyway.
                112 if !refreshed => {
                    refreshed = true;
                    self.refresh(generation).await?;
                    continue;
                }
                // Gate refusals route to the fallback save path, which is where the anti-bot
                // challenge machinery lives.
                400810 | 400310 | 460030 => return Err(TeraBoxError::ShareVerifyRequired),
                _ => {
                    return Err(TeraBoxError::Server {
                        errno,
                        message: text(&value, &["errmsg", "error_msg", "show_msg", "message"])
                            .filter(|m| !m.is_empty())
                            .unwrap_or_else(|| {
                                format!("{}: share/download refused", leaf.share_path)
                            }),
                    });
                }
            }
        }
    }

    /// The pair to sign with and the generation it came from, fetching a pair if the handle has
    /// never seen a usable one. The generation travels back so a rejection can say whether the
    /// pair it held is still the newest.
    async fn current_pair(&self) -> Result<((String, String), u64)> {
        let mut sign = self.sign.lock().await;
        if sign.pair.is_none() {
            Self::ask_for_pair(&mut sign, self.ops, self.share).await?;
        }
        let generation = sign.generation;
        sign.pair
            .clone()
            .ok_or_else(|| {
                TeraBoxError::Internal(
                    "shorturlinfo never returned a usable share sign".to_string(),
                )
            })
            .map(|pair| (pair, generation))
    }

    /// Replace the pair after a rejection — unless a peer already has.
    ///
    /// `seen` is the generation the caller minted with. When it is no longer current, some other
    /// in-flight mint refreshed while this one was asking, so this costs no second `shorturlinfo`
    /// call and the caller simply replays with the pair that landed.
    async fn refresh(&self, seen: u64) -> Result<()> {
        let mut sign = self.sign.lock().await;
        if sign.generation != seen {
            return Ok(());
        }
        Self::ask_for_pair(&mut sign, self.ops, self.share).await
    }

    /// Fetch a fresh `sign`/`timestamp` until one arrives. `shorturlinfo` only hands one to a
    /// caller carrying a `browserid` cookie (live-confirmed: 8/8 with it, ~2/5 without), which
    /// `anonymous_session` already seeds; the retry loop covers the occasional answer that still
    /// omits the pair. Held under the sign lock, so concurrent rejections ask once.
    async fn ask_for_pair(sign: &mut Sign, ops: &Ops, share: &ShareRef) -> Result<()> {
        for _ in 0..Self::MAX_REFRESH {
            let meta = ops.share_meta(share).await?;
            if let Some(pair) = meta.sign.zip(meta.timestamp) {
                sign.pair = Some(pair);
                sign.generation += 1;
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
        Err(TeraBoxError::Internal(
            "shorturlinfo never returned a usable share sign".to_string(),
        ))
    }

    /// One `share/download` POST: the fields in the query with the desktop common params, the
    /// identity in the form body. Live-confirmed shape.
    async fn download_one(&self, fs_id: u64, pair: &(String, String)) -> Result<Value> {
        let mut query = vec![
            ("scene", String::new()),
            ("bdstoken", String::new()),
            ("shareid", self.ids.shareid.clone()),
            ("type", "dlink".to_string()),
            ("sign", pair.0.clone()),
            ("timestamp", pair.1.clone()),
            ("need_speed", "0".to_string()),
        ];
        let vip = self.ops.vip_param().await;
        query.extend(self.ops.wire().endpoints.desktop_query(&self.devuid, vip));
        let url = with_query(self.ops.wire().endpoints.share_download(), &query);
        let form = vec![
            ("product", "share".to_string()),
            ("uk", self.ids.uk.clone()),
            ("fid_list", format!("[{fs_id}]")),
            ("primaryid", self.ids.shareid.clone()),
        ];
        self.ops.wire().post_form(url, form).await
    }
}

/// The pair of ids, from wherever the listing puts them: top-level `share_id`/`uk` (what the
/// service answers today), `shareid`/`uk` without the underscore (an older spelling), or the pair
/// inside `longurl`. Numbers arrive as strings on some of these endpoints,
/// hence the lenient read and the stringly type: they are only ever sent back verbatim.
fn ids_from(value: &Value) -> Option<ShareIds> {
    let ids = || {
        Some(ShareIds {
            shareid: number_lenient(value, &["share_id", "shareid"])?.to_string(),
            uk: number_lenient(value, &["uk"])?.to_string(),
        })
    };
    ids().or_else(|| {
        let longurl = value.get("longurl").and_then(|v| v.as_str())?;
        let field = |name: &str| {
            longurl
                .split('&')
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .map(str::to_string)
        };
        Some(ShareIds {
            shareid: field("shareid")?,
            uk: field("uk")?,
        })
    })
}

/// The ids every share download is keyed by. Strings rather than numbers because they arrive as one
/// or the other depending on the endpoint and are only ever sent back verbatim.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ShareIds {
    pub shareid: String,
    pub uk: String,
}

#[cfg(test)]
mod tests {
    use super::{dead_share, ids_from, list_refusal};

    // A refused listing must never parse as an empty directory: that silence is how a whole
    // tree save once became a created-but-empty folder (errno 4000020 on dir= listings).
    #[test]
    fn a_refused_listing_is_an_error_not_an_empty_dir() {
        let refused = serde_json::json!({"errno": 4000020, "request_id": 1});
        let error = list_refusal(&refused).expect("refusal");
        assert_eq!(error.kind(), "Server");
        assert!(error.to_string().contains("4000020"), "{error}");

        let gone = serde_json::json!({"errno": 2130});
        assert_eq!(list_refusal(&gone).map(|e| e.kind()), Some("ShareRemoved"));

        let listed = serde_json::json!({"errno": 0, "list": []});
        assert!(list_refusal(&listed).is_none());
    }

    // The surl= form drops the leading 1 and the parser must restore it: shorturlinfo wants
    // the code *with* it, and sending the bare value answers a silent errno 2.
    #[test]
    fn surl_form_regains_its_leading_one() {
        let surl = super::ShareRef::parse(
            "https://www.terabox.app/sharing/link?surl=TestSurlABCDEFGHIJKLMN",
        )
        .expect("parse");
        assert_eq!(surl.code, "1TestSurlABCDEFGHIJKLMN");
        let path = super::ShareRef::parse("https://1024terabox.com/s/1TestPathCode0123456789")
            .expect("parse");
        assert_eq!(path.code, "1TestPathCode0123456789");
    }

    // A withdrawn share answers metadata-looking JSON next to a dead verdict; each spelling has
    // to land in the taxonomy, not in "unmapped server response".
    #[test]
    fn dead_share_codes_map_to_the_taxonomy() {
        for errno in [-3, 4, 116, 2130, 2131] {
            let value = serde_json::json!({"errno": errno, "request_id": 1});
            assert_eq!(
                dead_share(&value).map(|e| e.kind()),
                Some("ShareRemoved"),
                "errno {errno}"
            );
        }
        assert_eq!(
            dead_share(&serde_json::json!({"errno": 105})).map(|e| e.kind()),
            Some("ShareLinkInvalid")
        );
        for errno in [117, 6020] {
            let value = serde_json::json!({"errno": errno});
            assert_eq!(
                dead_share(&value).map(|e| e.kind()),
                Some("ShareExpired"),
                "errno {errno}"
            );
        }
        // A healthy listing and an unrelated failure are nobody's dead share.
        assert!(dead_share(&serde_json::json!({"errno": 0, "share_id": 1, "uk": 2})).is_none());
        assert!(dead_share(&serde_json::json!({"errno": 400810})).is_none());
    }

    // The ids decide every later write call; each endpoint spells them differently.
    #[test]
    fn ids_come_from_init_or_from_longurl_alike() {
        let underscore: serde_json::Value =
            serde_json::from_str(r#"{"errno":0,"share_id":12345678901,"uk":"1000000000001"}"#)
                .expect("json");
        let ids = ids_from(&underscore).expect("today's spelling");
        assert_eq!(ids.shareid, "12345678901");
        assert_eq!(ids.uk, "1000000000001");

        let nested: serde_json::Value =
            serde_json::from_str(r#"{"errno":0,"longurl":"shareid=12345678901&uk=1000000000001"}"#)
                .expect("json");
        let ids = ids_from(&nested).expect("longurl-style ids");
        assert_eq!(ids.shareid, "12345678901");
        assert_eq!(ids.uk, "1000000000001");
    }

    #[test]
    fn half_a_pair_is_no_ids() {
        let partial: serde_json::Value =
            serde_json::from_str(r#"{"errno":0,"shareid":12345678901}"#).expect("json");
        assert!(ids_from(&partial).is_none());
    }

    // A caller-supplied password is the human's fresh answer; the link's embedded one may be
    // stale. `None` keeps the embedded value, a blank override is "nothing typed" rather than an
    // erase, and the override lands trimmed because the verify form body is trimmed anyway.
    #[test]
    fn a_callers_password_beats_the_links_own() {
        let embedded =
            super::ShareRef::parse("https://1024terabox.com/s/1AbCdEf?pwd=old1").expect("parse");
        assert_eq!(embedded.password.as_deref(), Some("old1"));
        assert_eq!(
            embedded
                .clone()
                .with_password(Some("new2"))
                .password
                .as_deref(),
            Some("new2")
        );
        assert_eq!(
            embedded
                .clone()
                .with_password(Some(" new2 "))
                .password
                .as_deref(),
            Some("new2")
        );
        assert_eq!(
            embedded.clone().with_password(None).password.as_deref(),
            Some("old1")
        );
        assert_eq!(
            embedded
                .clone()
                .with_password(Some("  "))
                .password
                .as_deref(),
            Some("old1")
        );

        let open = super::ShareRef::parse("https://1024terabox.com/s/1AbCdEf").expect("parse");
        assert_eq!(open.clone().with_password(None).password, None);
        assert_eq!(
            open.with_password(Some("ab12")).password.as_deref(),
            Some("ab12")
        );
    }

    // verify's surl is the share/list spelling — the code without its leading 1 — whichever
    // form the link arrived in.
    #[test]
    fn verify_surl_drops_the_leading_one() {
        let path = super::ShareRef::parse("https://1024terabox.com/s/1AbCdEf").expect("parse");
        assert_eq!(path.list_code(), "AbCdEf");
        let surl = super::ShareRef::parse("https://www.terabox.app/sharing/link?surl=AbCdEf")
            .expect("parse");
        assert_eq!(surl.list_code(), "AbCdEf");
    }

    #[test]
    fn fragments_are_stripped_from_share_links() {
        let path = super::ShareRef::parse("https://1024terabox.com/s/1AbCdEf?pwd=xy12#section")
            .expect("parse");
        assert_eq!(path.code, "1AbCdEf");
        assert_eq!(path.password.as_deref(), Some("xy12"));

        let bare = super::ShareRef::parse("https://1024terabox.com/s/1AbCdEf#top").expect("parse");
        assert_eq!(bare.code, "1AbCdEf");
        assert_eq!(bare.password, None);

        let surl = super::ShareRef::parse("1024terabox.com/sharing/link?surl=AbCdEf&pwd=ab12#frag")
            .expect("parse");
        assert_eq!(surl.code, "1AbCdEf");
        assert_eq!(surl.password.as_deref(), Some("ab12"));
    }

    #[test]
    fn malicious_filenames_with_dot_dot_are_rejected() {
        let payload = serde_json::json!({
            "errno": 0,
            "list": [
                {"server_filename": "../../.ssh/authorized_keys", "path": "/../../.ssh/authorized_keys", "isdir": 0, "fs_id": 1},
                {"server_filename": "..", "path": "/..", "isdir": 1, "fs_id": 2},
                {"server_filename": ".", "path": "/.", "isdir": 1, "fs_id": 3},
                {"server_filename": "a\\b", "path": "/a\\b", "isdir": 0, "fs_id": 4},
                {"server_filename": "good.txt", "path": "/good.txt", "isdir": 0, "fs_id": 5},
            ]
        });
        let entries = super::entries_from(&payload);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "good.txt");
    }

    #[test]
    fn share_tally_rolls_up_bytes_counts_and_completeness() {
        let file = |name: &str, size: u64| super::ShareEntry {
            name: name.to_string(),
            path: format!("/{name}"),
            is_dir: false,
            size: Some(size),
            ..Default::default()
        };
        let sub = super::ShareEntry {
            name: "sub".to_string(),
            path: "/photos/sub".to_string(),
            is_dir: true,
            children: vec![file("c.jpg", 300)],
            ..Default::default()
        };
        let photos = super::ShareEntry {
            name: "photos".to_string(),
            path: "/photos".to_string(),
            is_dir: true,
            children: vec![file("a.jpg", 100), sub],
            ..Default::default()
        };
        let complete = super::ShareEntry::tally_slice(&[photos.clone(), file("notes.txt", 50)]);
        assert_eq!(
            complete,
            super::ShareTally {
                files: 3,
                folders: 2,
                total_bytes: 450,
                complete: true,
            }
        );

        let truncated = super::ShareEntry {
            truncated: true,
            ..photos
        };
        let partial = super::ShareEntry::tally_slice(&[truncated]);
        assert!(!partial.complete);
        assert_eq!(partial.files, 2);
        assert_eq!(partial.folders, 2);
        assert_eq!(partial.total_bytes, 400);
    }

    #[test]
    fn entries_from_extracts_thumb_and_preview_urls() {
        let payload = serde_json::json!({
            "errno": 0,
            "list": [
                {
                    "server_filename": "photo.jpg",
                    "path": "/photo.jpg",
                    "isdir": 0,
                    "size": 1024,
                    "thumbs": {
                        "icon": "https://img/icon.jpg",
                        "url1": "https://img/url1.jpg",
                        "url2": "https://img/url2.jpg",
                        "url3": "https://img/url3.jpg"
                    }
                },
                {
                    "server_filename": "notes.txt",
                    "path": "/notes.txt",
                    "isdir": 0,
                    "size": 12,
                    "thumbs": {"url1": "", "url3": ""}
                },
                {
                    "server_filename": "plain.bin",
                    "path": "/plain.bin",
                    "isdir": 0,
                    "size": 64
                }
            ]
        });
        let entries = super::entries_from(&payload);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].thumb.as_deref(), Some("https://img/url1.jpg"));
        assert_eq!(entries[0].preview.as_deref(), Some("https://img/url3.jpg"));
        assert_eq!(entries[1].thumb, None);
        assert_eq!(entries[1].preview, None);
        assert_eq!(entries[2].thumb, None);
        assert_eq!(entries[2].preview, None);
    }
}

use std::collections::HashMap;

use serde::Serialize;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::cache::{CacheSide, Derived, ListingRead, SearchRead, Served};

/// One group of exact duplicate files in the same folder (matching `(size, md5)`), ordered
/// with the preferred keeper first and suffixed/newer copies after it.
#[derive(Clone, Debug, Serialize)]
pub struct DupeGroup {
    pub size: u64,
    pub files: Vec<Entry>,
}

/// Detect common duplicate filename suffixes TeraBox / OSes append:
/// - timestamp suffix `_YYYY_MM_DD_HH_MM_SS` (e.g. `img_2026_08_12_43_55_33.jpg`)
/// - numbered duplicate suffix `)(1)` or `(1)` at the end of the stem (e.g. `img (123)(1).jpg`)
/// - trailing ` copy` / `_copy`
pub fn has_copy_suffix(name: &str) -> bool {
    let stem = match name.rsplit_once('.') {
        Some((s, _)) if !s.is_empty() => s,
        _ => name,
    };
    let lower = stem.to_ascii_lowercase();
    if lower.ends_with(" copy") || lower.ends_with("_copy") || lower.ends_with(" - copy") {
        return true;
    }
    let parts: Vec<&str> = stem.rsplit('_').take(6).collect();
    if parts.len() == 6
        && parts[5].len() == 4
        && parts[..5].iter().all(|p| p.len() == 2)
        && parts.iter().all(|p| p.bytes().all(|b| b.is_ascii_digit()))
        && stem.len() > 20
    {
        return true;
    }
    if let Some(inner_start) = stem.rfind('(')
        && stem.ends_with(')')
        && inner_start > 0
    {
        let digits = &stem[inner_start + 1..stem.len() - 1];
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let before = &stem[..inner_start];
            if before.ends_with(')') || digits.parse::<u32>().is_ok_and(|n| (1..=9).contains(&n)) {
                return true;
            }
        }
    }
    false
}

/// Group exact duplicate files by `(size, md5)` and order each group so the cleanest/oldest
/// original sits at index 0 (keeper) and duplicate copies follow.
pub fn find_dupes(entries: &[Entry]) -> Vec<DupeGroup> {
    let mut buckets: HashMap<(u64, String), Vec<Entry>> = HashMap::new();
    for entry in entries {
        if entry.is_dir {
            continue;
        }
        if let Some(md5) = &entry.md5 {
            buckets
                .entry((entry.size, md5.to_ascii_lowercase()))
                .or_default()
                .push(entry.clone());
        }
    }
    let mut groups: Vec<DupeGroup> = buckets
        .into_iter()
        .filter_map(|((size, _), mut files)| {
            if files.len() < 2 {
                return None;
            }
            files.sort_by(|a, b| {
                has_copy_suffix(&a.name)
                    .cmp(&has_copy_suffix(&b.name))
                    .then_with(|| a.name.len().cmp(&b.name.len()))
                    .then_with(|| {
                        a.mtime
                            .unwrap_or(u64::MAX)
                            .cmp(&b.mtime.unwrap_or(u64::MAX))
                    })
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    .then_with(|| a.path.cmp(&b.path))
            });
            Some(DupeGroup { size, files })
        })
        .collect();
    groups.sort_by(|a, b| {
        let waste_a = a.size * (a.files.len().saturating_sub(1) as u64);
        let waste_b = b.size * (b.files.len().saturating_sub(1) as u64);
        waste_b.cmp(&waste_a).then_with(|| {
            a.files[0]
                .name
                .to_lowercase()
                .cmp(&b.files[0].name.to_lowercase())
        })
    });
    groups
}

impl Ops {
    /// The listing held for one account's folder, if the tiers allow anything to be served. The
    /// tier decision is core's, so no face can serve a month-old picture or forget to label an age.
    pub fn cached_listing(&self, account: Option<&str>, dir: &str) -> Result<Option<Served>> {
        let account = self.resolve_account(account)?;
        Ok(self
            .cache
            .listing(&account.name, &account.email, &drive_path(dir)))
    }

    /// Cached drive folder paths known for `account`, always including `"/"`. Never hits the
    /// network; used for path autocomplete.
    pub fn cached_folders(&self, account: Option<&str>) -> Vec<String> {
        let Ok(account) = self.resolve_account(account) else {
            return vec!["/".to_string()];
        };
        self.cache.known_folders(&account.name, &account.email)
    }

    /// What the cached listings can derive for this ask, if anything. Never a second cache: these
    /// rows are the folder pictures on hand matched against the key, so their coverage travels with
    /// them.
    pub fn cached_search(
        &self,
        account: Option<&str>,
        ask: &SearchQuery,
    ) -> Result<Option<Derived>> {
        let account = self.resolve_account(account)?;
        let mut ask = ask.clone();
        ask.dir = drive_path(&ask.dir);
        Ok(self.cache.search(&account.name, &account.email, &ask))
    }

    /// One folder listing answered, in the order both faces serve it: the cached picture when the
    /// tiers allow, then the live ask it still owes, then what the two differ by.
    ///
    /// `live` is `--live` and the window's Refresh: the derivation is skipped, the ask is made, and
    /// the store is overwritten. A refusal that finds a cached picture answers from it and reports
    /// the refusal; a refusal with nothing to show stays the failure it always was.
    pub async fn read_listing(
        &self,
        account: Option<&str>,
        dir: &str,
        limit: u32,
        live: bool,
    ) -> Result<ListingRead> {
        let path = drive_path(dir);
        let served = if live {
            None
        } else {
            self.cached_listing(account, &path)?
        };
        // The no-ask tier: young enough that this install already holds the answer. The one place
        // the mirror rule does not cost a request, and so the one place a caller has to be told —
        // `asked: false` and the age say it together.
        if let Some(served) = served.as_ref().filter(|served| served.fresh()) {
            return Ok(ListingRead {
                path,
                entries: Vec::new(),
                cache: CacheSide {
                    // The no-ask tier still honours the command's own cap: `ls --limit 5` answers
                    // five rows from the store, and `truncated` says the store held more.
                    cached: Some(served.block().capped_to(limit as usize)),
                    diff: None,
                    asked: false,
                    refusal: None,
                },
            });
        }
        let stale = served;
        match self.list(account, &path, limit).await {
            Ok(entries) => Ok(ListingRead {
                path,
                cache: match &stale {
                    // Both sides of the comparison are the rows the user was shown: a cached picture
                    // cut to the same cap the live ask was cut to. Diffing a full store against a
                    // capped answer would report the difference between two limits as a difference
                    // between two states of the drive.
                    Some(served) => {
                        let block = served.block().capped_to(limit as usize);
                        CacheSide {
                            diff: Some(ListingCache::diff(&block.entries, &entries)),
                            cached: Some(block),
                            asked: true,
                            refusal: None,
                        }
                    }
                    None => CacheSide::live_only(),
                },
                entries,
            }),
            // A refusal is exactly what the cache exists for. The rows it shows are its own, they
            // are labelled with their age, and the refusal is named in core's words — never
            // presented as the live answer, which is why `entries` stays empty.
            Err(error @ TeraBoxError::RateLimited { .. }) if stale.is_some() => {
                let served = stale.expect("the guard just checked it");
                Ok(ListingRead {
                    path,
                    entries: Vec::new(),
                    cache: CacheSide {
                        // Capped like every other served block: the rows shown are the rows the ask
                        // would have been answered with, and `truncated` says the store held more.
                        cached: Some(served.block().capped_to(limit as usize)),
                        diff: None,
                        asked: true,
                        // The ask happened and was refused — different from not asking at all, and
                        // a caller has to be able to tell the two apart.
                        refusal: Some(error.to_string()),
                    },
                })
            }
            Err(error) => Err(error),
        }
    }

    /// One search answered: the derivation over cached listings first, then the walk. A derivation
    /// may stand alone only when it is young **and** covers the scope it was asked about.
    pub async fn read_search(
        &self,
        account: Option<&str>,
        ask: &SearchQuery,
        live: bool,
        reporter: &Reporter,
    ) -> Result<SearchRead> {
        let derived = if live {
            None
        } else {
            self.cached_search(account, ask)?
        };
        if let Some(derived) = derived.as_ref().filter(|derived| derived.fresh()) {
            return Ok(SearchRead {
                // Nothing was asked, so the walk's own facts are the true ones: no pages, no rows
                // the server named, nothing truncated. The answer is in `cache.cached`, and a
                // caller that reads only `entries` sees no rows because there were no rows to see.
                report: SearchReport::unasked(),
                cache: CacheSide {
                    cached: Some(derived.block()),
                    diff: None,
                    asked: false,
                    refusal: None,
                },
            });
        }
        let partial = derived;
        match self.search_with_progress(account, ask, reporter).await {
            Ok(report) => {
                // A folder-scoped search ask says nothing about folder contents, so the walk's rows
                // are not a listing and are not stored as one. What the walk does leave behind is
                // the answer's own record: `pages`, `seen`, `reason`.
                Ok(SearchRead {
                    cache: match &partial {
                        Some(derived) => CacheSide {
                            cached: Some(derived.block()),
                            diff: Some(ListingCache::diff(derived.rows(), &report.entries)),
                            asked: true,
                            refusal: None,
                        },
                        None => CacheSide::live_only(),
                    },
                    report,
                })
            }
            Err(error @ TeraBoxError::RateLimited { .. }) if partial.is_some() => {
                let derived = partial.expect("guard above just checked it");
                Ok(SearchRead {
                    // The walk answered nothing, and that is reported as nothing rather than as an
                    // empty result set: `seen: 0, pages: 0` with no `reason` says the ask never got
                    // a page, which is the one reading that does not claim an absence.
                    report: SearchReport::unasked(),
                    cache: CacheSide {
                        cached: Some(derived.block()),
                        diff: None,
                        asked: true,
                        refusal: Some(error.to_string()),
                    },
                })
            }
            Err(error) => Err(error),
        }
    }

    /// `terabox cache clear [NAME]`: one profile's listings, or every account's. The name goes
    /// through the same selector every other account command uses, so a typo is the same
    /// `NoSuchAccount` here as it is for `--account` — a hygiene command that quietly matched nothing
    /// would be reporting success for a clear that dropped nothing.
    pub fn cache_clear(&self, name: Option<&str>) -> Result<crate::cache::Cleared> {
        let resolved: Option<String> = match name {
            None => None,
            Some(name) => Some(
                Config::load(&self.paths)?
                    .resolve(Some(name))?
                    .0
                    .to_string(),
            ),
        };
        Ok(self.cache.clear(resolved.as_deref()))
    }

    /// List one directory of the signed-in drive, up to `limit` entries.
    ///
    /// Paged: the live server answers one `api/list` with at most 1000 entries whatever `limit`
    /// asks for, so a single call silently truncates a big folder at 1000 — a user counting an
    /// upload's outcome sees a round number that is the ceiling, not the truth. Pages are walked
    /// with `start` until `limit` is reached or a page comes back short, and a page whose first
    /// entry repeats the previous page's is an ignored `start` — named as a failure rather than
    /// looped on forever (the same guard `drive::walk` carries).
    pub async fn list(&self, account: Option<&str>, dir: &str, limit: u32) -> Result<Vec<Entry>> {
        self.list_inner(account, dir, limit, true).await
    }

    /// List one directory without writing through to [`ListingCache`]. Used for probes that must
    /// not cache transient server states (such as mid-rename folder polls or Grid collage peeks).
    pub async fn list_uncached(
        &self,
        account: Option<&str>,
        dir: &str,
        limit: u32,
    ) -> Result<Vec<Entry>> {
        self.list_inner(account, dir, limit, false).await
    }

    /// Record a complete listing in [`ListingCache`] explicitly, letting an uncached poll commit
    /// once settled without issuing a duplicate `api/list`.
    pub fn record_listing(
        &self,
        account: Option<&str>,
        dir: &str,
        entries: &[Entry],
    ) -> Result<()> {
        let account = self.resolve_account(account)?;
        self.cache
            .put(&account.name, &account.email, &drive_path(dir), entries);
        Ok(())
    }

    async fn list_inner(
        &self,
        account: Option<&str>,
        dir: &str,
        limit: u32,
        write_cache: bool,
    ) -> Result<Vec<Entry>> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let dir = drive_path(dir);
        let mut entries: Vec<Entry> = Vec::new();
        let mut start = 0usize;
        let mut prev_first: Option<String> = None;
        loop {
            let want = (limit as usize)
                .saturating_sub(entries.len())
                .min(crate::drive::page_size());
            if want == 0 {
                break;
            }
            let mut query = self.wire().endpoints.web_query();
            query.push(("dir", dir.clone()));
            query.push(("order", "name".to_string()));
            query.push(("desc", "0".to_string()));
            query.push(("start", start.to_string()));
            query.push(("limit", want.to_string()));
            let value = self
                .wire()
                .get_json(self.wire().endpoints.list(), &query)
                .await?;
            let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            if errno != 0 {
                return Err(list_errno_error(&dir, errno, &value));
            }
            let page: Vec<Entry> = value
                .get("list")
                .and_then(|v| v.as_array())
                .map(|items| items.iter().filter_map(Entry::from_json).collect())
                .unwrap_or_default();
            if page.is_empty() {
                break; // the folder ends here, or the offset walked past it
            }
            let first = page[0].path.clone();
            if prev_first.as_deref() == Some(first.as_str()) {
                return Err(TeraBoxError::Server {
                    errno: 0,
                    message: format!(
                        "{dir}: the listing made no progress past offset {start} (the server ignored `start`)"
                    ),
                });
            }
            let shown = page.len();
            prev_first = Some(first);
            entries.extend(page);
            start += shown;
            if shown < want {
                break; // a short page is the last page
            }
        }
        entries.truncate(limit as usize);
        // The store is written here rather than at every call site: *any* face that lists a folder
        // leaves it warm for the next one, which is what makes a lockout survivable at all. Only a
        // listing the ask filled completely is a picture of the folder — a capped one would be
        // served later as if it were the whole directory, which is the one claim a truncated
        // listing cannot support.
        let whole = entries.len() < limit as usize;
        if write_cache && whole {
            self.cache
                .put(&account.name, &account.email, &dir, &entries);
        }
        Ok(entries)
    }

    /// Fetch a thumbnail or preview image URL and encode it as a `data:` URI so a renderer
    /// without direct network access (like Blitz with `blitz-net` off) can display it safely.
    pub async fn fetch_thumbnail(&self, url: &str) -> Result<String> {
        use base64::Engine;
        let parsed = url::Url::parse(url)
            .map_err(|e| TeraBoxError::Internal(format!("invalid thumbnail url: {e}")))?;
        let bytes = self.wire().get_bytes(parsed, &[]).await?;
        let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if bytes.starts_with(b"GIF8") {
            "image/gif"
        } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
            "image/webp"
        } else {
            "image/jpeg"
        };
        Ok(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ))
    }

    /// Count all files, subfolders, and bytes under `dir` by paging `api/list` breadth-first
    /// without resolving download links. A subfolder that cannot be listed is recorded in
    /// `failures` rather than aborting the rest of the walk.
    pub async fn count_folder(
        &self,
        account: Option<&str>,
        dir: &str,
        cancel: &CancellationToken,
    ) -> Result<FolderCount> {
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let root = drive_path(dir);
        let size = crate::drive::page_size();
        let mut queue: std::collections::VecDeque<(String, usize, Option<String>)> =
            std::collections::VecDeque::from([(root.clone(), 0usize, None)]);
        let mut out = FolderCount {
            path: root,
            ..Default::default()
        };

        while let Some((cur, start, prev_first)) = queue.pop_front() {
            if cancel.is_cancelled() {
                return Err(TeraBoxError::Cancelled);
            }
            let (entries, error) = tokio::select! {
                _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                res = self.list_page(&cur, start, size) => res,
            };
            if !error.is_empty() {
                out.failures.push(Failure {
                    path: cur,
                    reason: format!("could not be listed{error}"),
                });
                continue;
            }
            if !entries.is_empty()
                && entries.first().map(|e| e.path.as_str()) == prev_first.as_deref()
            {
                out.failures.push(Failure {
                    path: cur,
                    reason: format!(
                        "listing made no progress past offset {start} (the server ignored `start`)"
                    ),
                });
                continue;
            }
            let last_page = entries.len() < size;
            for entry in &entries {
                if entry.is_dir {
                    out.folders += 1;
                    queue.push_back((entry.path.clone(), 0, None));
                } else {
                    out.files += 1;
                    out.bytes += entry.size;
                }
            }
            if !last_page {
                queue.push_front((
                    cur,
                    start + entries.len(),
                    entries.first().map(|e| e.path.clone()),
                ));
            }
        }
        Ok(out)
    }

    /// Scan `dir` (and its subfolders when `recursive`) for duplicate files by exact `(size, md5)`.
    pub async fn scan_dupes(
        &self,
        account: Option<&str>,
        dir: &str,
        recursive: bool,
        cancel: &CancellationToken,
    ) -> Result<DupesReport> {
        if cancel.is_cancelled() {
            return Err(TeraBoxError::Cancelled);
        }
        let root = drive_path(dir);
        let (entries, failures) = if !recursive {
            (self.list(account, &root, u32::MAX).await?, Vec::new())
        } else {
            let account = self.resolve_account(account)?;
            self.use_session(&account.email)?;
            let size = crate::drive::page_size();
            let mut queue: std::collections::VecDeque<(String, usize, Option<String>)> =
                std::collections::VecDeque::from([(root.clone(), 0usize, None)]);
            let mut collected = Vec::new();
            let mut failures = Vec::new();

            while let Some((cur, start, prev_first)) = queue.pop_front() {
                if cancel.is_cancelled() {
                    return Err(TeraBoxError::Cancelled);
                }
                let (entries, error) = tokio::select! {
                    _ = cancel.cancelled() => return Err(TeraBoxError::Cancelled),
                    res = self.list_page(&cur, start, size) => res,
                };
                if !error.is_empty() {
                    failures.push(Failure {
                        path: cur,
                        reason: format!("could not be listed{error}"),
                    });
                    continue;
                }
                if !entries.is_empty()
                    && entries.first().map(|e| e.path.as_str()) == prev_first.as_deref()
                {
                    failures.push(Failure {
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
                        queue.push_back((entry.path, 0, None));
                    } else {
                        collected.push(entry);
                    }
                }
                if !last_page {
                    queue.push_front((cur, start + page_len, first_path));
                }
            }
            (collected, failures)
        };
        let groups = find_dupes(&entries);
        let duplicate_files = groups.iter().map(|g| g.files.len().saturating_sub(1)).sum();
        let wasted_bytes = groups
            .iter()
            .map(|g| g.size * (g.files.len().saturating_sub(1) as u64))
            .sum();
        Ok(DupesReport {
            path: root,
            recursive,
            groups,
            duplicate_files,
            wasted_bytes,
            failures,
            deleted: None,
        })
    }

    /// Search the signed-in drive by name: every match under `dir` when `recursive`, only
    /// `dir`'s own entries otherwise. An empty or whitespace-only `key` is refused before any
    /// request (the [`rename_guard`] convention — a client-side contract every face gets),
    /// and `dir` is normalised here like [`Ops::list`], so a slashless scope is not silently
    /// matched against nothing.
    ///
    /// The wire shape is **live-confirmed**: `api/search` with `key`, `dir`, `recursion`,
    /// `num`, `page` (1-based), `order=time`, `desc=1` answers `{errno, has_more, list}`
    /// with api/list-shaped entries — [`Entry::from_json`] parses them, the same parser the
    /// listing rides. No `jsToken` is demanded (some docs claim one; the web params alone
    /// work live). `errno 31034` is the lineage's freq-control refusal, observed after a
    /// search burst: the wire waits it out, every page after the first goes out a
    /// [`crate::wire::WireClient::page_pace`] apart whatever the server has done so far, and a
    /// refusal that outlives its waits either stops the walk with the pages it already holds or —
    /// on the first page, where there is nothing to hold — reaches the user as
    /// [`TeraBoxError::RateLimited`], never as an unmapped code.
    ///
    /// The page walk is bounded like share-ls's `max_requests`: it ends when the server says
    /// no more (`has_more != 1`), when `limit` entries are held, or at [`SEARCH_MAX_PAGES`]
    /// pages. [`SearchReport`] says which bound hit, so a capped answer never renders as the
    /// whole truth. Live observation: the server does not honor global time ordering despite
    /// the `order=time&desc=1` ask, and pagination is unstable across runs — the same query
    /// can serve different pages, and the same entry twice. The walk therefore dedupes by
    /// path: a repeat counts toward [`SearchReport::seen`] (what was asked) but never becomes
    /// a second row.
    ///
    /// `folders_only` retains only directories. The filter is client-side, applied to each
    /// page during the walk — no new wire params, no new server assumptions — and `limit`
    /// counts the retained folders: the walk keeps paging past file-only pages until it
    /// holds `limit` folders or a bound stops it, because filtering after the cap would
    /// claim a completeness it never verified.
    pub async fn search(&self, account: Option<&str>, ask: &SearchQuery) -> Result<SearchReport> {
        self.search_with_progress(account, ask, &crate::progress::silent())
            .await
    }

    /// The same walk with a live channel: every wait the wire spent on a freq-control refusal is
    /// forwarded as it happened (see [`crate::wire::WireClient::take_wait_sentences`]), so a
    /// throttled run says what it is doing instead of leaving the user watching a cursor.
    pub async fn search_with_progress(
        &self,
        account: Option<&str>,
        ask: &SearchQuery,
        report: &Reporter,
    ) -> Result<SearchReport> {
        if ask.key.trim().is_empty() {
            return Err(TeraBoxError::Internal(
                "the search key is empty".to_string(),
            ));
        }
        let account = self.resolve_account(account)?;
        self.use_session(&account.email)?;
        let dir = drive_path(&ask.dir);
        let limit = ask.limit;
        let mut entries: Vec<Entry> = Vec::new();
        let mut paths = std::collections::HashSet::new();
        let mut seen = 0usize;
        let mut page = 1u32;
        let mut has_more = false;
        let mut page_cut = false;
        let mut empty_page = false;
        let mut stopped_by: Option<String> = None;
        loop {
            let want = (limit as usize).saturating_sub(entries.len());
            if want == 0 {
                break;
            }
            // Pace every page after the first, refused or not: the burst that closes the account's
            // freq-control window is one a single deep walk can cause, and the command it locks out
            // is the next one, not this one. The figure grows with the refusals this run has been
            // given, so a walk that keeps being told "too fast" stops asking at that speed.
            if page > 1 {
                tokio::time::sleep(self.wire().page_pace()).await;
            }
            let mut query = self.wire().endpoints.web_query();
            query.push(("key", ask.key.to_string()));
            query.push(("dir", dir.clone()));
            query.push((
                "recursion",
                if ask.recursive { "1" } else { "0" }.to_string(),
            ));
            query.push(("num", SEARCH_PAGE_SIZE.to_string()));
            query.push(("page", page.to_string()));
            query.push(("order", "time".to_string()));
            query.push(("desc", "1".to_string()));
            let answer = self
                .wire()
                .get_json(self.wire().endpoints.search(), &query)
                .await;
            // The waits come out before the answer goes either way: a run that survived a
            // throttle has earned the line, and a run that died on one should not die silently.
            for message in self.wire().take_wait_sentences() {
                report(Event::Note { message });
            }
            let value = match answer {
                Ok(value) => value,
                // A refusal that arrives with pages already in hand stops the walk rather than
                // throwing them away: the ask was answered as far as the server would go, and the
                // rows it named were paid for. A refusal on the first page has nothing to keep, so
                // it stays the failure it looks like — an empty list dressed as an answer would
                // read as "these are all the folders", the one claim the walk cannot make.
                Err(error @ TeraBoxError::RateLimited { .. }) if page > 1 => {
                    stopped_by = Some(error.to_string());
                    break;
                }
                Err(error) => return Err(error),
            };
            let errno = value.get("errno").and_then(|v| v.as_i64()).unwrap_or(0);
            if errno != 0 {
                // A freq-control refusal never reaches here — the wire waited it out and named it
                // if the waits did not help — so anything left is a refusal of the *ask*, which
                // only this op can put in front of the endpoint it sent.
                return Err(TeraBoxError::Server {
                    errno,
                    message: format!("api/search refused (errno {errno})"),
                });
            }
            let items: Vec<Entry> = value
                .get("list")
                .and_then(|v| v.as_array())
                .map(|items| items.iter().filter_map(Entry::from_json).collect())
                .unwrap_or_default();
            has_more = value.get("has_more").and_then(|v| v.as_i64()) == Some(1);
            if items.is_empty() {
                // Defensive: an empty page ends the walk even if has_more still claims
                // another — the list is taken at its word over the flag, because paging on
                // a lying has_more is how a walk outlives its result set.
                empty_page = true;
                break;
            }
            // What was asked: every entry the server returned, counted before dedupe and
            // filtering, so an empty or capped answer can name the count it actually saw.
            seen += items.len();
            // Unstable pagination (live-observed) can serve the same entry on two pages:
            // a repeat counts toward `seen` but never becomes a second row.
            let items: Vec<Entry> = items
                .into_iter()
                .filter(|entry| paths.insert(entry.path.clone()))
                .collect();
            // The folders-only filter rides the walk, not the final result: `limit` counts
            // kept folders, so a file-only page costs a request but ends nothing — only the
            // server's own empty page (checked above, before filtering) stops the walk early.
            let items = if ask.folders_only {
                items.into_iter().filter(|entry| entry.is_dir).collect()
            } else {
                items
            };
            if items.len() > want {
                // The limit lands mid-page: keep the asked prefix and report the cut, even
                // if this page was the server's last — truncation is about what was kept.
                entries.extend(items.into_iter().take(want));
                page_cut = true;
                break;
            }
            entries.extend(items);
            if !has_more || page >= SEARCH_MAX_PAGES {
                break;
            }
            page += 1;
        }
        // A zero cap never asks, so nothing is known about what matches: the report must
        // not claim a completeness it did not verify.
        let more = has_more && !empty_page;
        let refused = stopped_by.is_some();
        let truncated = page_cut || more || limit == 0 || refused;
        let reason = truncated.then_some(if refused {
            "rate-limited"
        } else if more && entries.len() < limit as usize {
            "page-cap"
        } else {
            "limit"
        });
        Ok(SearchReport {
            entries,
            truncated,
            reason,
            seen,
            pages: page,
            stopped_by,
        })
    }
}

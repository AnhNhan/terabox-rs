//! The read cache: folder listings, keyed by account *and* path, each one remembered with the
//! moment it was fetched.
//!
//! **A mirror, not a substitute.** Nothing here answers *instead* of the drive. The cache removes
//! waiting and survives a lockout; the live ask is still owed. It is not a request budget, and no
//! line of this module, or of the output it feeds, may read as "we stopped asking".
//!
//! Two kinds of key, one store:
//!
//! - a **listing** is addressed by `(account, path)`. The account half is the profile the command
//!   resolved, so `auth switch` cannot paint the previous account's drive — the defect path-only
//!   keys carried, invisible while every face re-asked and fatal the moment a listing could be
//!   served. A profile *name* is not an identity, though: `auth login --as NAME --force` moves a
//!   name onto a different account, so every slot also records the email it was fetched for and a
//!   mismatch is never served. Keying by identity alone would have traded one bug for another — a
//!   same-account re-login after a rename would throw a warm store away for nothing — so the name
//!   stays the key and the identity stays the check.
//! - a **whole account** is addressed by the account alone: [`ListingCache::clear`] is
//!   `terabox cache clear [NAME]`, the same call `auth logout` pays when a profile is removed, and
//!   the report it returns counts listings **by account**. Drive paths are the private part and are
//!   never printed.
//!
//! Age is the contract. Each value carries the one `SystemTime` it was fetched at, and the tiers
//! read it: under [`FRESH_MAX`] the picture may stand alone with no ask at all, up to
//! [`SERVABLE_MAX`] it is served *beside* the live answer with its age named, past that it is not
//! served. The store is bounded by bytes ([`CEILING_BYTES`]) and evicts oldest-fetched first,
//! because a whole-drive browse is what it is sized for; a folder-count cap would bound the wrong
//! thing, evicting a busy root while leaving a thousand empty folders alone.
//!
//! Persistence is on by default and encrypted at rest with AES-256-GCM under a random key held in
//! the keyring — a listing is a picture of someone's private drive, so it never touches disk in the
//! clear. With no keyring reachable there is no disk cache at all: memory only, never plaintext.
//! The file is created `0600`, and a file found group- or world-readable is repaired to `0600` when
//! the store is opened, because the requirements say state material is never world-readable. Where a
//! platform has no portable file mode (Windows) nothing here can honour that: the file sits inside
//! the user's profile, where the ACL is what restricts it, and that is stated rather than pretended.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, AeadCore, OsRng, Payload};
use aes_gcm::{Aes256Gcm, KeyInit};
use base64::Engine;
use serde::{Deserialize, Serialize};

use crate::config::Paths;
use crate::ops::{Entry, SearchQuery};
use crate::secrets::SERVICE;

/// Keyring user holding the random cache key (distinct from any account identity).
const KEY_USER: &str = "listing-cache-key";

/// The persisted format. Bumped the day keys gained their account half and values gained their
/// fetch time; anything else on disk is **not this format** and reads as an empty cache, never as a
/// failure — the resume-state rule: the safe reading of a store this build cannot parse is "nothing
/// here". 3 added the identity beside each listing, which is what lets a profile name moved onto a
/// different account notice.
const FORMAT: u32 = 3;

/// A listing this young may be served with no live ask at all. Measured against a person, not
/// against the server: it is the span in which someone coming back to a folder means the folder they
/// just looked at. It is also how long another device's change can go unseen here, which is why every
/// served answer names its age and never the drive's authority.
pub const FRESH_MAX: Duration = Duration::from_secs(10 * 60);

/// The oldest picture still served. Past it the answer is a month stale and the honesty rule wins:
/// it is not served at all, and the live ask stands alone.
pub const SERVABLE_MAX: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The store's ceiling in bytes, and the only bound on how much drive it holds: no folder-count cap.
/// 16 MiB is on the order of a million serialized entries, so a whole-drive browse fits inside it —
/// which is what this is sized for, and what a smaller bound would quietly stop doing. Past the
/// ceiling the oldest-fetched listings go first.
pub const CEILING_BYTES: usize = 16 * 1024 * 1024;

/// One stored listing, with the two facts every promise here is made of.
#[derive(Debug, Clone)]
struct Slot {
    entries: Vec<Entry>,
    /// The identity this picture was taken **for** — the email behind the profile name in the key.
    /// The key's account half is a profile name, and a name can be moved onto a different identity
    /// by `auth login --as NAME --force` or by an edit to `config.toml`. Without this field the
    /// store cannot tell a profile *refresh* (the same identity, a new session — the cache should
    /// survive it) from a *reassignment* (a different account inheriting the name — it must not),
    /// and a warm store would serve one account's drive to another through the very no-ask tier
    /// that promises the picture is current. A slot whose identity no longer matches its profile's
    /// is never served, and goes on sight.
    identity: String,
    /// When this picture was taken — the one clock per value, wall-clock because a listing has to
    /// age across process restarts and an `Instant` cannot.
    fetched_at: SystemTime,
    /// The serialized weight of `entries`, so eviction bounds bytes without re-encoding the whole
    /// store on every write.
    bytes: usize,
}

#[derive(Default)]
struct State {
    /// `(account, path)` → the listing. One store, two key kinds: the account half is what makes a
    /// whole-account operation a lookup rather than a scan the caller has to remember to do.
    slots: HashMap<(String, String), Slot>,
    cipher: Option<Aes256Gcm>,
    /// Sum of the slots' `bytes`, maintained on every insert, remove and eviction.
    bytes: usize,
}

/// What the cache holds for one folder, with its age. The age rides along because a served answer is
/// only honest with it named in the same breath.
#[derive(Debug, Clone)]
pub struct Served {
    pub entries: Vec<Entry>,
    pub age_secs: u64,
}

impl Served {
    /// Young enough to stand on its own, with no live ask.
    pub fn fresh(&self) -> bool {
        self.age_secs < FRESH_MAX.as_secs()
    }

    /// The machine-face block: one folder, seen once.
    pub fn block(&self) -> CachedBlock {
        CachedBlock {
            entries: self.entries.clone(),
            folders: 1,
            age_secs: self.age_secs,
            holes: None,
            complete: None,
            truncated: false,
        }
    }
}

/// What the store can derive for one search ask. There is **no search-result cache**: these rows are
/// the cached folder listings matched against the key, so coverage is a fact about what this install
/// has listed, not about what the drive holds — and it travels beside the rows for that reason.
#[derive(Debug, Clone)]
pub struct Derived {
    pub entries: Vec<Entry>,
    /// Cached folder listings the match ran over — the "from N cached folders" of the label.
    pub folders: usize,
    /// Folders inside the asked scope that no listing of their own backs: the holes that make this a
    /// partial picture. Zero is the store saying *this scope* is fully listed — never the drive.
    pub holes: usize,
    /// The oldest contributing listing, so one age speaks for the whole answer.
    pub age_secs: u64,
    /// Whether the ask's own `limit` cut the derivation: the store held more than it was allowed to
    /// say. A bound, like the walk's page cap — never "that is everything". Which rows the cut kept
    /// is the first `limit` **by path**, not the first the store's `HashMap` visited, so the same
    /// warm store gives the same answer in every process.
    pub truncated: bool,
}

impl Derived {
    /// Whether the asked scope is fully listed here. Explicitly *not* a claim about the whole drive
    /// unless the scope was the whole drive.
    pub fn complete(&self) -> bool {
        self.holes == 0
    }

    /// The no-ask tier applies to a derivation only when it is young **and** covers the scope: a
    /// partial picture is not an answer worth withholding the ask over, however fresh its rows are.
    pub fn fresh(&self) -> bool {
        self.age_secs < FRESH_MAX.as_secs() && self.complete() && !self.truncated
    }

    pub fn rows(&self) -> &[Entry] {
        &self.entries
    }

    pub fn block(&self) -> CachedBlock {
        CachedBlock {
            entries: self.entries.clone(),
            folders: self.folders,
            age_secs: self.age_secs,
            holes: Some(self.holes),
            complete: Some(self.complete()),
            truncated: self.truncated,
        }
    }
}

/// The cached half of one read, in the shape `--json` carries and the faces label. Kept a block of
/// its own rather than merged with the live answer: a row's source is a property of the ask, not of
/// the row.
#[derive(Debug, Clone, Serialize)]
pub struct CachedBlock {
    pub entries: Vec<Entry>,
    /// Listings the answer came from: one for a folder's own picture, N for a derivation.
    pub folders: usize,
    /// The oldest contributing listing, so one age speaks for the block.
    pub age_secs: u64,
    /// Derivations only: folders inside the asked scope with no listing of their own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub holes: Option<usize>,
    /// Derivations only: whether that scope is covered here. `Some(false)` is the store admitting it
    /// has not listed part of what was asked about.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complete: Option<bool>,
    /// Whether the ask's own row cap cut this block: the store held more than it was allowed to say.
    /// A bound, like the walk's page cap — never "that is everything".
    pub truncated: bool,
}

impl CachedBlock {
    /// Apply the caller's row cap, and remember that it was applied. Both sides of a comparison come
    /// through here, so a diff can never report rows as "no longer held" because one side was cut
    /// and the other was not.
    pub fn capped_to(mut self, limit: usize) -> Self {
        if self.entries.len() > limit {
            self.entries.truncate(limit);
            self.truncated = true;
        }
        self
    }
}

/// What a live answer says about a served one: the paths it adds, and the served paths it no longer
/// holds. Counts, never rows — the rows the live answer brought back are already in `entries`.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct Diff {
    pub added: usize,
    pub gone: usize,
}

impl Diff {
    pub fn empty(&self) -> bool {
        self.added == 0 && self.gone == 0
    }
}

/// The cache's contribution to one read, flattened beside the live answer so `data.entries` stays
/// the live answer exactly as it was before the cache existed.
#[derive(Debug, Clone, Serialize)]
pub struct CacheSide {
    /// The rows the cache served, with their coverage and age — `None` when it had nothing. A caller
    /// reads this rather than inferring from an empty live answer that the folder was empty.
    pub cached: Option<CachedBlock>,
    /// What the live answer adds and what the cache no longer holds. `None` when there was no live
    /// answer to compare against: with nothing to diff, a diff would be an invention.
    pub diff: Option<Diff>,
    /// Whether the command asked the drive at all. `false` is the no-ask tier and only the no-ask
    /// tier — the one place this feature does not pay for a request, so a caller is told rather than
    /// left to guess it from a `cached` block it did not ask for.
    pub asked: bool,
    /// Core's own sentence for a refusal that stopped the ask while the cache had rows to show. Set
    /// only when the cache answered *instead of* a refused ask: a walk refused mid-way keeps
    /// reporting through its own `reason` and `stopped_by`, and rows the walk did bring back are
    /// never re-described here.
    pub refusal: Option<String>,
}

impl CacheSide {
    /// Nothing from the cache: the live answer is the whole answer, and it was asked for.
    pub fn live_only() -> Self {
        Self {
            cached: None,
            diff: None,
            asked: true,
            refusal: None,
        }
    }

    /// Whether the cache had rows to show.
    pub fn served(&self) -> bool {
        self.cached.is_some()
    }

    /// The cache answered where the drive refused: the exit-0 shape of a lockout.
    pub fn served_instead_of_refusal(&self) -> bool {
        self.refusal.is_some() && self.served()
    }
}

/// One folder listing answered: the live rows, and the cache beside them.
#[derive(Debug, Clone, Serialize)]
pub struct ListingRead {
    pub path: String,
    /// The live answer. Empty when the no-ask tier meant no ask was made, or when the ask was
    /// refused and the cache answered instead — which is why this and `cached.entries` are two
    /// fields and never one list.
    pub entries: Vec<Entry>,
    #[serde(flatten)]
    pub cache: CacheSide,
}

/// One search answered: the walk's own report, and the cache beside it. `report.entries` stays the
/// live answer; the derivation is never folded into it.
#[derive(Debug, Clone, Serialize)]
pub struct SearchRead {
    #[serde(flatten)]
    pub report: crate::ops::SearchReport,
    #[serde(flatten)]
    pub cache: CacheSide,
}

/// What a clear did. Counts by account; the drive paths are the part that stays private, and this is
/// the shape `cache clear` prints and serializes — which is why no field of it names a path.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Cleared {
    /// `(profile, listings dropped)`, sorted by profile so the report is deterministic.
    pub accounts: Vec<(String, usize)>,
    pub listings: usize,
    pub entries: usize,
    pub bytes: usize,
}

pub struct ListingCache {
    state: Mutex<State>,
    file: PathBuf,
    /// The byte ceiling this instance enforces. Production builds it at [`CEILING_BYTES`]; a test
    /// that wants to prove eviction builds it lower, the way `TERABOX_LIST_PAGE_SIZE` lets paging be
    /// proven against a fixture instead of a 200-entry folder.
    ceiling: usize,
    no_keyring: bool,
}

impl ListingCache {
    /// Open the store, reading the persisted file when persistence is enabled — which it is by
    /// default, gated the way the window's toggle has always been: no keyring reachable, no disk
    /// cache.
    ///
    /// The file's mode is tightened here, **before** the keyring gate and regardless of `enabled`.
    /// The requirement is that state material is never world-readable, and the previous build left
    /// this file `0644`; a repair that only ran once a cipher was in hand would leave it
    /// world-readable indefinitely on exactly the machines the rule is written for — a headless box,
    /// a session with the secret service down, `TERABOX_NO_KEYRING` — where nothing else in the
    /// module is ever reached. Repaired rather than deleted: the contents are encrypted, and a
    /// keyring that comes back tomorrow should not find its store destroyed by a transient failure
    /// today.
    pub fn new(paths: &Paths, enabled: bool) -> Self {
        let cache = Self {
            state: Mutex::new(State::default()),
            file: paths.state_dir.join("listings.cache"),
            ceiling: CEILING_BYTES,
            no_keyring: paths.keyring_disabled(),
        };
        repair_mode(&cache.file);
        if enabled {
            cache.enable();
        }
        cache
    }

    /// Whether an encrypted disk cache is active: keyring present and persistence enabled.
    pub fn persisted(&self) -> bool {
        self.state
            .lock()
            .map(|s| s.cipher.is_some())
            .unwrap_or(false)
    }

    /// The listing held for one account's folder, `None` when nothing servable is. The tier decision
    /// lives here, not in the caller, so no face can serve a month-old picture; the identity check
    /// lives here too, so a profile whose name now points at a different account is never served the
    /// picture the previous one paid for.
    pub fn listing(&self, account: &str, identity: &str, path: &str) -> Option<Served> {
        let path = normalize(path);
        let st = self.state.lock().ok()?;
        let slot = st.slots.get(&(account.to_string(), path))?;
        if slot.identity != identity {
            return None;
        }
        let age = age_secs(slot.fetched_at);
        if age >= SERVABLE_MAX.as_secs() {
            return None;
        }
        Some(Served {
            entries: slot.entries.clone(),
            age_secs: age,
        })
    }

    /// Forget every listing whose recorded identity is not the one the profile holds now, and report
    /// how many went. Called when a profile is moved onto a different account, so a reassignment
    /// destroys the previous account's picture instead of leaving it unreadable on disk; the read
    /// side checks identity too, so a store edited by hand cannot serve a mismatched slot even
    /// before this runs.
    pub fn forget_identity(&self, account: &str, identity: &str) -> usize {
        let keys: Vec<(String, String)> = {
            let mut st = match self.state.lock() {
                Ok(st) => st,
                Err(_) => return 0,
            };
            let account_has_slots = st.slots.keys().any(|(owner, _)| owner == account);
            let keys: Vec<(String, String)> = st
                .slots
                .iter()
                .filter(|((owner, _), slot)| owner == account && slot.identity != identity)
                .map(|(key, _)| key.clone())
                .collect();
            if keys.is_empty() {
                drop(st);
                if !account_has_slots {
                    self.remove_folder_thumbs_for_account(Some(account));
                }
                return 0;
            }
            for key in &keys {
                if let Some(slot) = st.slots.remove(key) {
                    st.bytes = st.bytes.saturating_sub(slot.bytes);
                }
            }
            persist(&st, &self.file);
            keys
        };
        self.remove_folder_thumbs_for_account(Some(account));
        keys.len()
    }

    /// Remember one folder's listing, stamped now and bound to the identity it was fetched for.
    pub fn put(&self, account: &str, identity: &str, path: &str, entries: &[Entry]) {
        self.put_at(account, identity, path, entries, SystemTime::now());
    }

    /// The same write at an explicit fetch time: the hook that lets a test age a listing instead of
    /// sleeping ten minutes, and therefore the only way to lie to the tiers. Every production call
    /// site goes through [`Self::put`].
    pub fn put_at(
        &self,
        account: &str,
        identity: &str,
        path: &str,
        entries: &[Entry],
        fetched_at: SystemTime,
    ) {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        let path = normalize(path);
        let bytes = weight(entries);
        if let Some(old) = st.slots.insert(
            (account.to_string(), path),
            Slot {
                entries: entries.to_vec(),
                identity: identity.to_string(),
                fetched_at,
                bytes,
            },
        ) {
            st.bytes = st.bytes.saturating_sub(old.bytes);
        }
        st.bytes += bytes;
        evict(&mut st, self.ceiling);
        persist(&st, &self.file);
    }

    /// Drop one folder's picture: what a write into that folder owes, since its contents changed and
    /// the listing on hand is no longer a listing of it. Anything derived from it goes with it,
    /// because a derivation was never stored separately — it is recomputed from these rows.
    pub fn invalidate(&self, account: &str, folder: &str) {
        let folder = normalize(folder);
        let _ = std::fs::remove_file(self.folder_thumb_path(account, &folder));
        self.drop(account, |p| p == folder);
    }

    /// Drop one folder's picture **and every picture inside it**: what a delete or a move away owes,
    /// since a listing of `/Media/raw` kept after `/Media/raw` was deleted is a picture of a folder
    /// that is gone.
    pub fn invalidate_subtree(&self, account: &str, path: &str) {
        let path = normalize(path);
        let subtree_thumbs: Vec<String> = {
            let mut out = vec![path.clone()];
            if let Ok(st) = self.state.lock() {
                for (owner, p) in st.slots.keys() {
                    if owner == account && (p == &path || p.starts_with(&format!("{path}/"))) {
                        out.push(p.clone());
                    }
                }
            }
            out
        };
        for folder in subtree_thumbs {
            let _ = std::fs::remove_file(self.folder_thumb_path(account, &folder));
        }
        self.drop(account, |p| p == path || p.starts_with(&format!("{path}/")));
    }

    /// Forget listings: everything, or one account's share of them. This is `terabox cache clear
    /// [NAME]`, and the debt `auth logout` pays for the profile it forgets.
    pub fn clear(&self, account: Option<&str>) -> Cleared {
        self.remove_folder_thumbs_for_account(account);
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(_) => return Cleared::default(),
        };
        let victims: Vec<(String, String)> = st
            .slots
            .keys()
            .filter(|(a, _)| account.is_none_or(|want| a == want))
            .cloned()
            .collect();
        if victims.is_empty() {
            return Cleared::default();
        }
        let mut rows: HashMap<String, (usize, usize, usize)> = HashMap::new();
        for key in victims {
            let Some(slot) = st.slots.remove(&key) else {
                continue;
            };
            st.bytes = st.bytes.saturating_sub(slot.bytes);
            let row = rows.entry(key.0).or_default();
            row.0 += 1;
            row.1 += slot.entries.len();
            row.2 += slot.bytes;
        }
        let mut accounts: Vec<(String, usize)> =
            rows.iter().map(|(a, (n, _, _))| (a.clone(), *n)).collect();
        accounts.sort();
        let cleared = Cleared {
            accounts,
            listings: rows.values().map(|r| r.0).sum(),
            entries: rows.values().map(|r| r.1).sum(),
            bytes: rows.values().map(|r| r.2).sum(),
        };
        persist(&st, &self.file);
        cleared
    }

    /// Answer a search ask from the listings on hand. Matching follows the drive's own rule — a
    /// case-insensitive substring of the name, the same needle the window's folder filter uses — and
    /// says how much of the scope it actually looked at. Slots recorded for another identity are not
    /// part of this account's answer, exactly as in [`Self::listing`].
    pub fn search(&self, account: &str, identity: &str, ask: &SearchQuery) -> Option<Derived> {
        let st = self.state.lock().ok()?;
        let ask_dir = normalize(&ask.dir);
        let needle = ask.key.trim().to_lowercase();
        if needle.is_empty() {
            return None;
        }
        let scope: Vec<(&str, &Slot)> = st
            .slots
            .iter()
            .filter(|((owner, path), slot)| {
                owner == account
                    && slot.identity == identity
                    && age_secs(slot.fetched_at) < SERVABLE_MAX.as_secs()
                    && in_scope(path, &ask_dir, ask.recursive)
            })
            .map(|((_, path), slot)| (path.as_str(), slot))
            .collect();
        if scope.is_empty() {
            return None;
        }
        // Coverage, in two parts: the scope folder itself must be listed, or nothing here says what
        // sits at that level; and every folder the listings name inside the scope must be listed too.
        // Together that is transitive over everything the store can see, so `complete` means *this
        // scope is fully listed* — a statement about the store, never about the drive.
        let listed_here = |p: &str| scope.iter().any(|(path, _)| *path == p);
        let mut holes = 0usize;
        if !listed_here(&ask_dir) {
            holes += 1;
        }
        if ask.recursive {
            let mut named: HashSet<&str> = HashSet::new();
            for (_, slot) in scope.iter() {
                for entry in &slot.entries {
                    if entry.is_dir && in_scope(&entry.path, &ask_dir, true) {
                        named.insert(entry.path.as_str());
                    }
                }
            }
            holes += named.iter().filter(|p| !listed_here(p)).count();
        }
        // Every match is collected first and only then cut. `scope` comes from a `HashMap`, so a cut
        // taken *during* this loop would keep whichever rows the hash happened to visit first: with
        // two or more cached folders inside the asked scope, the same warm store would print a
        // different subset on the next run, and a bounded search would read as flaky. Sort by path
        // first, cut after, and the answer is the first `limit` rows of the scope — the same answer
        // every process gives, and the same one `--limit` means on the live walk.
        let mut seen: HashSet<String> = HashSet::new();
        let mut entries = Vec::new();
        for (_, slot) in scope.iter() {
            for entry in &slot.entries {
                if ask.folders_only && !entry.is_dir {
                    continue;
                }
                if !entry.name.to_lowercase().contains(&needle) {
                    continue;
                }
                if seen.insert(entry.path.clone()) {
                    entries.push((*entry).clone());
                }
            }
        }
        // An empty derivation is not an answer: the face shows nothing and asks. A cached block
        // appears only when there are rows to put in it.
        if entries.is_empty() {
            return None;
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let want = ask.limit as usize;
        // The count decides, not the walk order: this many matches existed, so the rows past the cap
        // are the ones that were not said.
        let truncated = entries.len() > want;
        entries.truncate(want);
        Some(Derived {
            entries,
            folders: scope.len(),
            holes,
            age_secs: scope
                .iter()
                .map(|(_, slot)| age_secs(slot.fetched_at))
                .max()?,
            truncated,
        })
    }

    /// Unique sorted list of drive directory paths currently known in the store for `(account,
    /// identity)` (including `"/"` and child directories present inside non-expired cached
    /// listings). Used by UI destination inputs for instant offline/live path autocomplete.
    pub fn known_folders(&self, account: &str, identity: &str) -> Vec<String> {
        let mut folders = std::collections::BTreeSet::from(["/".to_string()]);
        let Ok(st) = self.state.lock() else {
            return folders.into_iter().collect();
        };
        for ((owner, path), slot) in &st.slots {
            if owner != account
                || slot.identity != identity
                || age_secs(slot.fetched_at) >= SERVABLE_MAX.as_secs()
            {
                continue;
            }
            folders.insert(path.clone());
            for entry in &slot.entries {
                if entry.is_dir && !entry.path.is_empty() {
                    folders.insert(entry.path.clone());
                }
            }
        }
        folders.into_iter().collect()
    }

    /// The paths a live answer adds over a served one, and the served paths it no longer holds.
    /// Compared by drive path — the identity a row has.
    pub fn diff(served: &[Entry], live: &[Entry]) -> Diff {
        let held: HashSet<&str> = served.iter().map(|e| e.path.as_str()).collect();
        let now: HashSet<&str> = live.iter().map(|e| e.path.as_str()).collect();
        Diff {
            added: live
                .iter()
                .filter(|e| !held.contains(e.path.as_str()))
                .count(),
            gone: served
                .iter()
                .filter(|e| !now.contains(e.path.as_str()))
                .count(),
        }
    }

    /// Turn persistence on or off. Off removes the file: a store that went on writing after the user
    /// said "no disk copy" would be a broken promise, not a preference.
    pub fn set_enabled(&self, on: bool) {
        if on {
            self.enable();
        } else {
            let mut st = match self.state.lock() {
                Ok(st) => st,
                Err(_) => return,
            };
            st.cipher = None;
            let _ = std::fs::remove_file(&self.file);
            let _ = std::fs::remove_dir_all(self.folder_thumbs_dir());
        }
    }

    fn folder_thumbs_dir(&self) -> PathBuf {
        self.file.with_file_name("folder-thumbs")
    }

    fn folder_thumb_path(&self, account: &str, folder: &str) -> PathBuf {
        let folder = normalize(folder);
        let acct_hex = hex_digest(account.as_bytes());
        let folder_hex = hex_digest(folder.as_bytes());
        self.folder_thumbs_dir()
            .join(format!("{acct_hex}_{folder_hex}.enc"))
    }

    fn remove_folder_thumbs_for_account(&self, account: Option<&str>) {
        let dir = self.folder_thumbs_dir();
        match account {
            None => {
                let _ = std::fs::remove_dir_all(&dir);
            }
            Some(acct) => {
                let prefix = format!("{}_", hex_digest(acct.as_bytes()));
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        if entry
                            .file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with(&prefix))
                        {
                            let _ = std::fs::remove_file(entry.path());
                        }
                    }
                }
            }
        }
    }

    /// Load encrypted folder collage data URIs for `(account, folder)`. Returns `None` when
    /// persistence is off or no keyring cipher is available (never reads plaintext).
    pub fn folder_thumbs_get(&self, account: &str, folder: &str) -> Option<Vec<String>> {
        let folder = normalize(folder);
        let st = self.state.lock().ok()?;
        let cipher = st.cipher.as_ref()?;
        let raw = std::fs::read(self.folder_thumb_path(account, &folder)).ok()?;
        if raw.len() <= 12 {
            return None;
        }
        let nonce = aes_gcm::Nonce::from_slice(&raw[..12]);
        let aad = folder_thumb_aad(account, &folder);
        let pt = cipher
            .decrypt(
                nonce,
                Payload {
                    msg: &raw[12..],
                    aad: &aad,
                },
            )
            .ok()?;
        serde_json::from_slice::<Vec<String>>(&pt).ok()
    }

    /// Encrypt and persist up to 4 folder collage data URIs for `(account, folder)` with the
    /// same keyring-gated AES-256-GCM cipher as listings. No-op without a keyring or when off.
    pub fn folder_thumbs_put(&self, account: &str, folder: &str, uris: &[String]) {
        let folder = normalize(folder);
        let st = match self.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        let Some(cipher) = st.cipher.as_ref() else {
            return;
        };
        let capped: Vec<&String> = uris.iter().take(4).collect();
        let Ok(pt) = serde_json::to_vec(&capped) else {
            return;
        };
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let aad = folder_thumb_aad(account, &folder);
        let Ok(ct) = cipher.encrypt(
            &nonce,
            Payload {
                msg: pt.as_ref(),
                aad: &aad,
            },
        ) else {
            return;
        };
        let mut blob = Vec::with_capacity(12 + ct.len());
        blob.extend_from_slice(nonce.as_slice());
        blob.extend_from_slice(&ct);
        let dir = self.folder_thumbs_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return;
        }
        write_private(&self.folder_thumb_path(account, &folder), &blob);
    }

    fn enable(&self) {
        if self.no_keyring {
            return;
        }
        let Some(cipher) = key_cipher() else { return };
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        st.cipher = Some(cipher);
        if let Some((slots, bytes)) = read_disk(&st, &self.file) {
            st.slots = slots;
            st.bytes = bytes;
        }
    }

    fn drop<F: Fn(&str) -> bool>(&self, account: &str, doomed: F) {
        let mut st = match self.state.lock() {
            Ok(st) => st,
            Err(_) => return,
        };
        let keys: Vec<(String, String)> = st
            .slots
            .keys()
            .filter(|(owner, p)| owner == account && doomed(p))
            .cloned()
            .collect();
        if keys.is_empty() {
            return;
        }
        for key in keys {
            if let Some(slot) = st.slots.remove(&key) {
                st.bytes = st.bytes.saturating_sub(slot.bytes);
            }
        }
        persist(&st, &self.file);
    }
}

/// Seconds since the value was fetched, saturating at zero for a clock that ran backwards. A machine
/// whose clock moved behind the fetch time holds a listing younger than it looks, and an answer that
/// claims to be negative seconds old is not worth the honesty it would buy.
fn age_secs(fetched_at: SystemTime) -> u64 {
    SystemTime::now()
        .duration_since(fetched_at)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// Whether `path` is inside an ask's scope: the folder itself, or beneath it when recursive. The root
/// needs its own arm — `/` already ends in the separator, so the prefix a child carries is `/`, not
/// `//`, and a naive join would scope every recursive root ask to nothing.
fn in_scope(path: &str, dir: &str, recursive: bool) -> bool {
    if path == dir {
        return true;
    }
    if !recursive {
        return false;
    }
    if dir == "/" {
        return path.starts_with('/');
    }
    path.starts_with(&format!("{dir}/"))
}

/// A drive path with its leading slash, matching the normalisation the ops layer applies — a cache
/// key built a second way would silently miss every write it is supposed to drop.
fn normalize(path: &str) -> String {
    let mut parts = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn folder_thumb_aad(account: &str, folder: &str) -> Vec<u8> {
    let mut aad = Vec::with_capacity(account.len() + 1 + folder.len());
    aad.extend_from_slice(account.as_bytes());
    aad.push(0u8);
    aad.extend_from_slice(folder.as_bytes());
    aad
}

/// The store's weight for one listing, taken as its serialized length: the same bytes the encrypted
/// file will carry, so the ceiling means what it says about the file on disk.
fn weight(entries: &[Entry]) -> usize {
    serde_json::to_string(entries)
        .map(|s| s.len())
        .unwrap_or_else(|_| {
            entries
                .iter()
                .map(|e| e.name.len() + e.path.len() + 32)
                .sum()
        })
}

/// Drop oldest-fetched listings until the store fits under `ceiling`.
fn evict(st: &mut State, ceiling: usize) {
    if st.bytes <= ceiling {
        return;
    }
    let mut order: Vec<(SystemTime, String, String)> = st
        .slots
        .iter()
        .map(|((account, path), slot)| (slot.fetched_at, account.clone(), path.clone()))
        .collect();
    order.sort();
    for (_, account, path) in order {
        if st.bytes <= ceiling {
            break;
        }
        if let Some(slot) = st.slots.remove(&(account, path)) {
            st.bytes = st.bytes.saturating_sub(slot.bytes);
        }
    }
}

/// Get or mint the random key in the keyring. `None` is exactly the condition under which we refuse
/// to write a disk cache.
fn key_cipher() -> Option<Aes256Gcm> {
    if std::env::var_os("TERABOX_NO_KEYRING").is_some() {
        return None;
    }
    let entry = keyring::Entry::new(SERVICE, KEY_USER).ok()?;
    let raw = match entry.get_password() {
        Ok(raw) => raw,
        Err(keyring::Error::NoEntry) => {
            let key = Aes256Gcm::generate_key(&mut OsRng);
            let b64 = base64::engine::general_purpose::STANDARD.encode(key.as_slice());
            entry.set_password(&b64).ok()?;
            b64
        }
        Err(_) => return None,
    };
    let bytes = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    Aes256Gcm::new_from_slice(&bytes).ok()
}

#[derive(Serialize, Deserialize)]
struct Persisted {
    format: u32,
    listings: Vec<PersistedListing>,
}

#[derive(Serialize, Deserialize)]
struct PersistedListing {
    account: String,
    /// The identity the picture was taken for; see [`Slot::identity`]. Absent in a file written
    /// before the reassignment hole was closed, which is why the format number moved: such a file
    /// reads as empty rather than serving undated pictures to whoever holds the name.
    identity: String,
    path: String,
    fetched_at: u64,
    entries: Vec<Entry>,
}

fn persist(st: &State, file: &Path) {
    let Some(cipher) = &st.cipher else { return };
    let persisted = Persisted {
        format: FORMAT,
        listings: st
            .slots
            .iter()
            .map(|((account, path), slot)| PersistedListing {
                account: account.clone(),
                identity: slot.identity.clone(),
                path: path.clone(),
                fetched_at: slot
                    .fetched_at
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default(),
                entries: slot.entries.clone(),
            })
            .collect(),
    };
    let Ok(json) = serde_json::to_vec(&persisted) else {
        return;
    };
    let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
    let Ok(ct) = cipher.encrypt(&nonce, json.as_ref()) else {
        return;
    };
    let mut blob = nonce.to_vec();
    blob.extend_from_slice(&ct);
    write_private(
        file,
        base64::engine::general_purpose::STANDARD
            .encode(blob)
            .as_bytes(),
    );
}

/// Write the file `0600` atomically via a temporary sibling file and rename.
fn write_private(file: &Path, bytes: &[u8]) {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("cache");
    let tmp = file.with_file_name(format!(".{name}.tmp.{}.{seq}", std::process::id()));

    let opened = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)
        }
        #[cfg(not(unix))]
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
    };
    let Ok(mut handle) = opened else { return };
    if handle.write_all(bytes).is_err() || handle.flush().is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    drop(handle);
    // The create mode is masked by the process umask, so it is set again: a `0600` request under a
    // permissive umask is not the promise kept.
    repair_mode(&tmp);
    if std::fs::rename(&tmp, file).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Make an existing file owner-only, on the platforms that have a mode to set. Where they do not,
/// this is the documented limit rather than a failure: see the module note on Windows.
fn repair_mode(file: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(file).is_ok_and(|m| m.permissions().mode() & 0o777 != 0o600) {
            let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

/// Read the persisted store. Anything this build cannot understand — not base64, not this key, not
/// this format, not this shape — is an empty cache rather than an error. A listing store is never
/// worth failing a command over.
/// What a persisted file decodes to: the listings, and the bytes they weigh.
type Loaded = (HashMap<(String, String), Slot>, usize);

fn read_disk(st: &State, file: &Path) -> Option<Loaded> {
    let cipher = st.cipher.as_ref()?;
    let raw = std::fs::read_to_string(file).ok()?;
    repair_mode(file);
    let blob = base64::engine::general_purpose::STANDARD.decode(raw).ok()?;
    if blob.len() < 12 {
        return None;
    }
    let (nonce, ct) = blob.split_at(12);
    let pt = cipher.decrypt(aes_gcm::Nonce::from_slice(nonce), ct).ok()?;
    let persisted: Persisted = serde_json::from_slice(&pt).ok()?;
    if persisted.format != FORMAT {
        return None;
    }
    let mut slots = HashMap::new();
    let mut bytes = 0usize;
    for row in persisted.listings {
        let weight = weight(&row.entries);
        bytes += weight;
        slots.insert(
            (row.account, row.path),
            Slot {
                entries: row.entries,
                identity: row.identity,
                fetched_at: UNIX_EPOCH + Duration::from_secs(row.fetched_at),
                bytes: weight,
            },
        );
    }
    Some((slots, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity each test profile stands for. Names are the key; identities are what the store
    /// checks, so a test can move a name onto a different account and watch what the cache does.
    const WORK: &str = "me@work.com";
    const MEDIA: &str = "me@media.com";

    fn file_entry(name: &str) -> Entry {
        Entry {
            name: name.to_string(),
            path: format!("/root/{name}"),
            is_dir: false,
            size: 3,
            mtime: Some(1),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }
    }

    fn folder(name: &str, path: &str) -> Entry {
        Entry {
            name: name.to_string(),
            path: path.to_string(),
            is_dir: true,
            size: 0,
            mtime: Some(1),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }
    }

    fn ago(secs: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(secs)
    }

    fn ask(key: &str, dir: &str, recursive: bool, folders_only: bool, limit: u32) -> SearchQuery {
        SearchQuery {
            key: key.to_string(),
            dir: dir.to_string(),
            recursive,
            folders_only,
            limit,
        }
    }

    /// A temp store with the key held by the test rather than the keyring: the store's own rules,
    /// proven without a daemon, and with one key shared across two openings so a reopen is a real
    /// reopen.
    struct Harness {
        root: PathBuf,
        key: aes_gcm::Key<aes_gcm::Aes256Gcm>,
    }

    fn harness() -> Harness {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SERIAL: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "terabox-cache-{}-{}",
            std::process::id(),
            SERIAL.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        Harness {
            root,
            key: Aes256Gcm::generate_key(&mut OsRng),
        }
    }

    impl Harness {
        fn paths(&self) -> Paths {
            Paths {
                config_dir: self.root.clone(),
                state_dir: self.root.clone(),
                challenges_dir: self.root.clone(),
                session_file: self.root.join("session.json"),
                config_file: self.root.join("config.toml"),
                defaults_file: self.root.join("defaults.toml"),
                system_config_file: self.root.join("system.toml"),
                no_keyring: false,
            }
        }

        fn file(&self) -> PathBuf {
            self.root.join("listings.cache")
        }

        fn open(&self, ceiling: usize) -> ListingCache {
            let cache = ListingCache {
                state: Mutex::new(State {
                    slots: HashMap::new(),
                    cipher: Some(Aes256Gcm::new(&self.key)),
                    bytes: 0,
                }),
                file: self.file(),
                ceiling,
                no_keyring: false,
            };
            // Loaded outside the `if let`: in edition 2024 a temporary in the scrutinee lives until
            // the block ends, and the guard it holds would deadlock the re-lock below.
            let loaded = read_disk(&cache.state.lock().unwrap(), &cache.file);
            if let Some((slots, bytes)) = loaded {
                let mut st = cache.state.lock().unwrap();
                st.slots = slots;
                st.bytes = bytes;
            }
            cache
        }

        fn cleanup(&self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn a_listing_is_addressed_by_account_and_path() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[file_entry("a")]);
        assert!(cache.listing("work", WORK, "/Media").is_some());
        // The switch that used to repaint the previous account's drive now finds nothing.
        assert!(
            cache.listing("media", MEDIA, "/Media").is_none(),
            "account B is never served account A's listing"
        );
        cache.put("media", MEDIA, "/Media", &[file_entry("b")]);
        assert_eq!(
            cache.listing("media", MEDIA, "/Media").unwrap().entries[0].name,
            "b"
        );
        assert_eq!(
            cache.listing("work", WORK, "/Media").unwrap().entries[0].name,
            "a"
        );
        h.cleanup();
    }

    #[test]
    fn the_three_tiers_decide_what_is_served() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put_at("work", WORK, "/young", &[file_entry("a")], ago(60));
        cache.put_at("work", WORK, "/middle", &[file_entry("b")], ago(11 * 60));
        cache.put_at(
            "work",
            WORK,
            "/old",
            &[file_entry("c")],
            ago(SERVABLE_MAX.as_secs() + 10),
        );

        let young = cache.listing("work", WORK, "/young").expect("young served");
        assert!(young.fresh(), "under ten minutes stands alone, with no ask");
        let middle = cache
            .listing("work", WORK, "/middle")
            .expect("stale served");
        assert!(!middle.fresh(), "past ten minutes the live ask is owed");
        assert!(
            middle.age_secs >= 11 * 60 - 1,
            "and its age is named: {}",
            middle.age_secs
        );
        assert!(
            cache.listing("work", WORK, "/old").is_none(),
            "a month past is nothing"
        );
        h.cleanup();
    }

    #[test]
    fn a_reopened_store_keeps_its_age_across_processes() {
        let h = harness();
        h.open(CEILING_BYTES)
            .put_at("work", WORK, "/Media", &[file_entry("a")], ago(20 * 60));
        let reopened = h.open(CEILING_BYTES);
        let served = reopened.listing("work", WORK, "/Media").expect("persisted");
        assert!(
            !served.fresh(),
            "the fetch time survives the round trip, so the stale tier does too"
        );
        assert!(served.age_secs >= 20 * 60 - 2, "{}", served.age_secs);
        h.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_0600_on_create_and_repaired_when_found_looser() {
        use std::os::unix::fs::PermissionsExt;
        let h = harness();
        let mode = |file: &Path| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
        h.open(CEILING_BYTES)
            .put("work", WORK, "/Media", &[file_entry("a")]);
        assert_eq!(mode(&h.file()), 0o600, "a new cache file is owner-only");

        // A file left group/world-readable by the previous build is repaired when the store opens,
        // not merely read.
        std::fs::set_permissions(h.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
        let reopened = h.open(CEILING_BYTES);
        assert_eq!(
            mode(&h.file()),
            0o600,
            "found loose, repaired to owner-only"
        );
        assert!(
            reopened.listing("work", WORK, "/Media").is_some(),
            "repairing the mode does not lose the store"
        );
        h.cleanup();
    }

    #[test]
    fn an_unreadable_or_old_format_file_reads_as_empty() {
        let h = harness();
        h.open(CEILING_BYTES)
            .put("work", WORK, "/Media", &[file_entry("a")]);

        // The shape this replaced: a bare map of path to entries.
        std::fs::write(h.file(), "{\"/Media\":[{\"name\":\"a\"}]}").unwrap();
        let reopened = h.open(CEILING_BYTES);
        assert!(
            reopened.listing("work", WORK, "/Media").is_none(),
            "an old-format file is an empty cache, not an error"
        );

        // A file under a key this store does not hold: the same empty answer.
        let other = Aes256Gcm::new(&Aes256Gcm::generate_key(&mut OsRng));
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ct = other.encrypt(&nonce, b"{\"format\":2}".as_slice()).unwrap();
        let mut blob = nonce.to_vec();
        blob.extend_from_slice(&ct);
        std::fs::write(
            h.file(),
            base64::engine::general_purpose::STANDARD.encode(blob),
        )
        .unwrap();
        assert!(
            h.open(CEILING_BYTES)
                .listing("work", WORK, "/Media")
                .is_none()
        );
        h.cleanup();
    }

    #[test]
    fn the_store_is_bounded_by_bytes_and_evicts_the_oldest_first() {
        let h = harness();
        // A ceiling two folder pictures can pass, so eviction is provable without a megabyte of
        // entries. The production bound is the same constant, sized up.
        let cache = h.open(250);
        cache.put_at(
            "work",
            WORK,
            "/oldest",
            &[file_entry("a1"), file_entry("a2"), file_entry("a3")],
            ago(3_000),
        );
        cache.put_at(
            "work",
            WORK,
            "/middle",
            &[file_entry("b1"), file_entry("b2")],
            ago(2_000),
        );
        cache.put_at("work", WORK, "/newest", &[file_entry("c1")], ago(10));
        let served_oldest = cache.listing("work", WORK, "/oldest");
        let served_newest = cache.listing("work", WORK, "/newest");
        let held = {
            let st = cache.state.lock().unwrap();
            st.bytes
        };
        assert!(held <= 250, "the store holds {held} over 250");
        assert!(
            served_oldest.is_none(),
            "the oldest-fetched listing went first, for the reader too"
        );
        assert!(served_newest.is_some(), "and the newest stayed");
        h.cleanup();
    }

    #[test]
    fn a_search_answer_is_derived_and_names_its_coverage() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put(
            "work",
            WORK,
            "/",
            &[folder("docs", "/docs"), folder("photos", "/photos")],
        );
        cache.put(
            "work",
            WORK,
            "/docs",
            &[folder("tax", "/docs/tax"), file_entry("note.txt")],
        );
        let derived = cache
            .search("work", WORK, &ask("tax", "/", true, true, 100))
            .expect("derived");
        assert_eq!(derived.entries.len(), 1);
        assert_eq!(derived.entries[0].path, "/docs/tax");
        assert_eq!(
            derived.folders, 2,
            "the label counts the listings it ran over"
        );
        // `photos` and `/docs/tax` are named but never listed: two holes, so this is two folders'
        // picture and not the drive's.
        assert_eq!(derived.holes, 2);
        assert!(
            !derived.complete(),
            "a partial picture must not read as the whole scope"
        );
        assert!(!derived.fresh(), "and it never stands in for the ask");
        h.cleanup();
    }

    #[test]
    fn a_fully_listed_scope_is_the_one_derivation_that_needs_no_ask() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[folder("raw", "/Media/raw")]);
        cache.put("work", WORK, "/Media/raw", &[file_entry("day1.jpg")]);
        let derived = cache
            .search("work", WORK, &ask("day", "/Media", true, false, 100))
            .expect("derived");
        assert_eq!(derived.holes, 0, "every folder the store names is listed");
        assert!(derived.complete());
        assert!(derived.fresh());
        h.cleanup();
    }

    #[test]
    fn a_derivation_never_crosses_into_another_account() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[file_entry("secret.jpg")]);
        assert!(
            cache
                .search("media", MEDIA, &ask("secret", "/", true, false, 100))
                .is_none(),
            "the other account's listing is not this account's answer"
        );
        h.cleanup();
    }

    #[test]
    fn a_write_drops_its_folder_and_nothing_else() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[folder("raw", "/Media/raw")]);
        cache.put("work", WORK, "/Media/raw", &[file_entry("day1.jpg")]);
        cache.put("work", WORK, "/Elsewhere", &[file_entry("x")]);
        // A file deleted out of /Media/raw costs that folder its picture, not its neighbours'.
        cache.invalidate("work", "/Media/raw");
        assert!(cache.listing("work", WORK, "/Media/raw").is_none());
        assert!(
            cache.listing("work", WORK, "/Media").is_some(),
            "the parent's rows did not change"
        );
        assert!(cache.listing("work", WORK, "/Elsewhere").is_some());
        // Deleting the folder itself takes its subtree with it: no picture of a gone folder.
        cache.put("work", WORK, "/Media/raw", &[file_entry("day1.jpg")]);
        cache.invalidate_subtree("work", "/Media/raw");
        assert!(cache.listing("work", WORK, "/Media/raw").is_none());
        // So a derivation over the scope has a hole and cannot answer on its own.
        assert!(
            cache
                .search("work", WORK, &ask("day", "/Media", true, false, 100))
                .is_none()
        );
        let derived = cache
            .search("work", WORK, &ask("ra", "/", true, true, 100))
            .expect("the root still names raw");
        assert!(!derived.complete(), "raw is gone, so it cannot be listed");
        h.cleanup();
    }

    /// A bounded derivation keeps the first rows **by path**, whatever order the store's `HashMap`
    /// hands its folders over in. Before the cut moved after the sort, this failed differently per
    /// process — four distinct subsets across eight runs of one identical store — which is what made
    /// a warm cached search read as a flaky test instead of a deterministic answer.
    ///
    /// Several independent stores are built rather than one because the property under test is
    /// *order-independence*: a single store samples one hash order per process, and a run can
    /// therefore miss the bug outright (measured: the buggy cut slipped past one scenario about a
    /// run in five). Each scenario keeps the scope folder's own match sorting **last**, so any order
    /// that visits it first changes the surviving rows and the assertion bites.
    #[test]
    fn a_limit_cut_keeps_the_first_rows_by_path_not_by_hash_order() {
        // Six scenarios: enough that the buggy cut survives all of them roughly once in sixty runs.
        for scenario in 0..6usize {
            let h = harness();
            let cache = h.open(CEILING_BYTES);
            // Four folders in scope, one match each, so which two survive a limit of 2 depends on
            // nothing but visit order. Paths are shuffled per scenario so each one samples a
            // different layout against the same assertion.
            let mut dirs = ["/Media", "/Media/a", "/Media/b", "/Media/c"];
            let mut paths = ["/Media/a/m2", "/Media/b/m3", "/Media/c/m4", "/Media/m1"];
            if scenario % 2 == 1 {
                dirs.swap(1, 3);
                paths.swap(1, 3);
            }
            if scenario % 3 == 2 {
                dirs.swap(0, 2);
                paths.swap(0, 2);
            }
            let rows: Vec<Entry> = paths
                .iter()
                .map(|p| Entry {
                    name: p.rsplit('/').next().unwrap_or_default().to_string(),
                    path: p.to_string(),
                    is_dir: false,
                    size: 1,
                    mtime: Some(1),
                    thumb: None,
                    preview: None,
                    md5: None,
                    fs_id: None,
                })
                .collect();
            for (dir, row) in dirs.iter().zip(rows.iter()) {
                cache.put("work", WORK, dir, std::slice::from_ref(row));
            }

            let derived = cache
                .search("work", WORK, &ask("m", "/Media", true, false, 2))
                .unwrap_or_else(|| panic!("scenario {scenario}: derived"));
            let got: Vec<&str> = derived.entries.iter().map(|e| e.path.as_str()).collect();
            assert_eq!(
                got,
                ["/Media/a/m2", "/Media/b/m3"],
                "scenario {scenario}: the cut keeps the lexicographically-first matches, \
                 not the hash's first visitors"
            );
            assert!(
                derived.truncated,
                "scenario {scenario}: four matched, two were said"
            );
            assert!(
                !derived.fresh(),
                "scenario {scenario}: a cut derivation never stands in for the ask"
            );
            h.cleanup();
        }
    }

    #[test]
    fn a_clear_reports_by_account_and_never_by_path() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[file_entry("a"), file_entry("b")]);
        cache.put("media", MEDIA, "/Docs", &[file_entry("c")]);
        let one = cache.clear(Some("work"));
        assert_eq!(one.accounts, vec![("work".to_string(), 1)]);
        assert_eq!(one.entries, 2);
        assert_eq!(one.listings, 1);
        assert!(
            cache.listing("media", MEDIA, "/Docs").is_some(),
            "untouched"
        );
        let all = cache.clear(None);
        assert_eq!(all.listings, 1);
        assert_eq!(all.accounts[0].0, "media");
        assert_eq!(
            cache.clear(None).listings,
            0,
            "already empty: clearing again drops nothing"
        );
        h.cleanup();
    }

    #[test]
    fn a_diff_counts_paths_not_rows() {
        let served = vec![file_entry("kept"), file_entry("gone")];
        let live = vec![file_entry("kept"), file_entry("new")];
        let d = ListingCache::diff(&served, &live);
        assert_eq!((d.added, d.gone), (1, 1));
        assert!(ListingCache::diff(&served, &served).empty());
        assert!(!ListingCache::diff(&[], &live).empty());
    }

    #[test]
    fn a_scope_predicate_scopes_the_root_too() {
        assert!(
            in_scope("/Media/raw", "/", true),
            "the root holds everything"
        );
        assert!(in_scope("/Media", "/Media", false));
        assert!(!in_scope("/Media/x", "/Media", false));
        assert!(in_scope("/Media/x", "/Media", true));
        assert!(!in_scope("/Other", "/Media", true));
        // The normalisation the ops layer applies, so a key and a lookup agree.
        assert_eq!(normalize("/Media/"), "/Media");
        assert_eq!(normalize("Media"), "/Media");
        assert_eq!(normalize("/"), "/");
    }

    #[test]
    fn the_needle_is_the_filters_needle() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put("work", WORK, "/Media", &[file_entry("Holiday.JPG")]);
        assert_eq!(
            cache
                .search(
                    "work",
                    WORK,
                    &ask("  holiday  ", "/Media", false, false, 100)
                )
                .unwrap()
                .entries
                .len(),
            1
        );
        assert!(
            cache
                .search("work", WORK, &ask("   ", "/Media", false, false, 100))
                .is_none(),
            "a blank key derives nothing, as it asks nothing"
        );
        h.cleanup();
    }

    #[test]
    fn an_asks_own_limit_is_a_bound_it_names() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        cache.put(
            "work",
            WORK,
            "/Media",
            &[file_entry("a1"), file_entry("a2"), file_entry("a3")],
        );
        let derived = cache
            .search("work", WORK, &ask("a", "/Media", false, false, 2))
            .unwrap();
        assert_eq!(derived.entries.len(), 2);
        assert!(
            derived.truncated,
            "the store held more than it was allowed to say"
        );
        assert!(!derived.fresh(), "and so it is not an answer alone");
        h.cleanup();
    }

    #[test]
    fn a_profile_moved_onto_another_identity_is_never_served_the_old_pictures() {
        let h = harness();
        let cache = h.open(CEILING_BYTES);
        // `work` holds account A, and its drive is listed.
        cache.put("work", WORK, "/Media", &[file_entry("a-privates.jpg")]);
        assert!(cache.listing("work", WORK, "/Media").is_some());
        // `--as work --force` onto account B: same name, different identity. The name is the key, so
        // without the recorded identity this is exactly where B would be handed A's drive — inside
        // the no-ask tier, where the label promises the picture is current.
        assert!(
            cache.listing("work", "me@other.com", "/Media").is_none(),
            "a mismatched identity is not served"
        );
        let ask = SearchQuery {
            key: "privates".to_string(),
            dir: "/".to_string(),
            recursive: true,
            folders_only: false,
            limit: 10,
        };
        assert!(
            cache.search("work", "me@other.com", &ask).is_none(),
            "and a derivation cannot read past the identity check either"
        );
        // The same identity logging in again (a session refresh) keeps the store — that is what a
        // refresh is for.
        assert!(cache.listing("work", WORK, "/Media").is_some());
        // `register` pays the debt on reassignment: the old pictures are gone, not merely hidden.
        assert_eq!(cache.forget_identity("work", "me@other.com"), 1);
        assert_eq!(
            cache.clear(Some("work")).listings,
            0,
            "nothing of A's left under the name"
        );
        h.cleanup();
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_file_is_still_made_unreadable_by_others() {
        // The repair must not depend on the keyring: with no cipher in hand — `TERABOX_NO_KEYRING`,
        // a headless box, the secret service down — a leftover `0644` file would otherwise sit
        // world-readable forever while the requirements promise it never does. This reaches the
        // store through `new`, the same door production uses, and never installs a key.
        use std::os::unix::fs::PermissionsExt;
        let h = harness();
        let paths = h.paths();
        std::fs::write(
            h.file(),
            base64::engine::general_purpose::STANDARD.encode([7u8; 64]),
        )
        .unwrap();
        std::fs::set_permissions(h.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            std::fs::metadata(h.file()).unwrap().permissions().mode() & 0o777,
            0o644
        );

        let cache = ListingCache::new(&paths, false);
        assert_eq!(
            std::fs::metadata(h.file()).unwrap().permissions().mode() & 0o777,
            0o600,
            "opening the store with no keyring still tightens the mode"
        );
        assert!(!cache.persisted(), "and still writes no disk cache");
        h.cleanup();
    }

    #[test]
    fn an_encrypted_file_holds_no_plaintext_and_round_trips() {
        let h = harness();
        h.open(CEILING_BYTES)
            .put("work", WORK, "/Media", &[file_entry("private-name.jpg")]);
        let raw = std::fs::read_to_string(h.file()).unwrap();
        assert!(!raw.contains('"'), "ciphertext is base64, not json");
        assert!(
            !raw.contains("private"),
            "a drive name must not sit in the clear"
        );
        assert!(!raw.starts_with('{'), "the envelope is not the plaintext");
        let reopened = h.open(CEILING_BYTES);
        assert_eq!(
            reopened.listing("work", WORK, "/Media").unwrap().entries[0].name,
            "private-name.jpg"
        );
        h.cleanup();
    }

    #[test]
    fn a_store_with_no_keyring_holds_no_disk_copy() {
        // The invariant persistence-on does not relax: no cipher, no file, ever.
        let h = harness();
        let cache = ListingCache::new(&h.paths(), false);
        cache.put("work", WORK, "/Media", &[file_entry("a")]);
        assert!(
            !h.file().exists(),
            "an unpersisted store must not write the drive's picture to disk"
        );
        assert!(
            cache.listing("work", WORK, "/Media").is_some(),
            "memory still answers"
        );
        assert!(!cache.persisted());
        cache.folder_thumbs_put(
            "work",
            "/Media",
            &["data:image/jpeg;base64,AAAA".to_string()],
        );
        assert!(
            !h.file().with_file_name("folder-thumbs").exists(),
            "an unpersisted store must not write folder thumbnails to disk"
        );
        h.cleanup();
    }

    #[test]
    fn folder_thumbs_are_encrypted_and_removed_when_disabled() {
        let h = harness();
        let store = h.open(1024 * 1024);
        let sample = vec![
            "data:image/jpeg;base64,SECRET_THUMB_1".to_string(),
            "data:image/png;base64,SECRET_THUMB_2".to_string(),
        ];
        store.folder_thumbs_put("work", "/Photos", &sample);

        let thumbs_dir = h.file().with_file_name("folder-thumbs");
        let files: Vec<_> = std::fs::read_dir(&thumbs_dir)
            .expect("thumbs dir")
            .flatten()
            .collect();
        assert_eq!(files.len(), 1);
        let raw = std::fs::read(files[0].path()).expect("raw blob");
        assert!(
            !raw.windows(11).any(|w| w == b"data:image/"),
            "folder thumbnail cache must never hold plaintext"
        );

        let reopened = h.open(1024 * 1024);
        assert_eq!(reopened.folder_thumbs_get("work", "/Photos"), Some(sample));
        assert_eq!(reopened.folder_thumbs_get("other", "/Photos"), None);

        reopened.set_enabled(false);
        assert!(!thumbs_dir.exists());
        h.cleanup();
    }

    #[test]
    fn clear_and_forget_identity_remove_folder_thumbs() {
        let h = harness();
        let store = h.open(1024 * 1024);
        let sample = vec!["data:image/jpeg;base64,AAA".to_string()];

        // Normalize keys on put/get/search.
        store.put("work", WORK, "//Photos/./Sub/", &[file_entry("a.jpg")]);
        assert!(store.listing("work", WORK, "/Photos/Sub").is_some());
        assert!(
            store
                .search(
                    "work",
                    WORK,
                    &SearchQuery {
                        key: "a.jpg".to_string(),
                        dir: "//Photos/./Sub/".to_string(),
                        recursive: false,
                        folders_only: false,
                        limit: 10,
                    }
                )
                .is_some()
        );

        store.folder_thumbs_put("work", "//Photos/", &sample);
        store.folder_thumbs_put("work", "/Photos/Sub", &sample);
        store.folder_thumbs_put("work", "/Docs", &sample);
        store.folder_thumbs_put("other", "/Photos", &sample);

        // Cross-account swapped file is rejected by AAD even if copied onto work's path.
        let src_other = store.folder_thumb_path("other", "/Photos");
        let forged_work = store.folder_thumb_path("work", "/Forged");
        std::fs::copy(&src_other, &forged_work).expect("copy");
        assert_eq!(store.folder_thumbs_get("work", "/Forged"), None);
        let _ = std::fs::remove_file(&forged_work);

        // invalidate_subtree removes folder & listed descendant thumbs, leaving /Docs and other intact.
        store.invalidate_subtree("work", "/Photos");
        assert_eq!(store.folder_thumbs_get("work", "/Photos"), None);
        assert_eq!(store.folder_thumbs_get("work", "/Photos/Sub"), None);
        assert_eq!(
            store.folder_thumbs_get("work", "/Docs"),
            Some(sample.clone())
        );
        assert_eq!(
            store.folder_thumbs_get("other", "/Photos"),
            Some(sample.clone())
        );

        // clear(Some("work")) clears work's remaining /Docs thumb without disturbing other.
        store.clear(Some("work"));
        assert_eq!(store.folder_thumbs_get("work", "/Docs"), None);
        assert_eq!(store.folder_thumbs_get("other", "/Photos"), Some(sample));

        // forget_identity clears other's folder thumbs when identity changes (or slots are absent).
        store.put("other", "me@other.com", "/Photos", &[file_entry("b.jpg")]);
        store.forget_identity("other", "new@other.com");
        assert_eq!(store.folder_thumbs_get("other", "/Photos"), None);
        h.cleanup();
    }

    #[test]
    fn known_folders_collects_cached_dirs_scoped_by_account_and_identity() {
        let h = harness();
        let store = h.open(1024 * 1024);
        let dir_entry = Entry {
            name: "Trips".to_string(),
            path: "/Photos/Trips".to_string(),
            is_dir: true,
            size: 0,
            mtime: None,
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        };
        store.put("work", WORK, "/Photos", &[dir_entry, file_entry("a.jpg")]);
        store.put(
            "other",
            "other@example.com",
            "/Secret",
            &[file_entry("x.jpg")],
        );

        let got = store.known_folders("work", WORK);
        assert_eq!(got, vec!["/", "/Photos", "/Photos/Trips"]);
        let wrong_id = store.known_folders("work", "other@example.com");
        assert_eq!(wrong_id, vec!["/"]);
        h.cleanup();
    }
}

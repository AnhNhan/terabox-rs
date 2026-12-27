//! Every raw endpoint URL, query parameter, and header the client knows about.
//!
//! This is the only module that knows TeraBox has an API. Nothing above it takes an `app_id` or a
//! token name.
//!
//! Paths marked **confirmed** were verified against the live server by a real request; the rest
//! are still unconfirmed.

use std::sync::OnceLock;

use url::Url;

pub const APP_ID: &str = "250528";
pub const CLIENT_TYPE: &str = "0";
pub const CHANNEL: &str = "dubox";
pub const WEB: &str = "1";

/// The desktop client version this client dresses itself as (`1.49.5`, fourth field `183`); the
/// share-save param set below is the live-confirmed template.
pub const DESKTOP_VERSION: &str = "1.49.5.183";

/// The desktop client's UA, built per platform:
/// `terabox;<version>;PC;PC-<Os>;<kernel release>;Terabox;WindowsTeraBox` — including the
/// literal trailing `WindowsTeraBox` on every OS.
pub fn user_agent() -> &'static str {
    static UA: OnceLock<String> = OnceLock::new();
    UA.get_or_init(|| {
        format!(
            "terabox;{DESKTOP_VERSION};PC;PC-{};{};Terabox;WindowsTeraBox",
            os_name(),
            kernel_release()
        )
    })
}

/// The app's platform token: `Linux` (with `-aarch64`/`-loong64`/`-mips64el` variants), `Mac`,
/// or `Windows`.
fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "Mac"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else if cfg!(target_arch = "aarch64") {
        "Linux-aarch64"
    } else {
        "Linux"
    }
}

/// The kernel release the app embeds in its UA and channel: `uname -r` up to the first `-`.
fn kernel_release() -> &'static str {
    static REL: OnceLock<String> = OnceLock::new();
    REL.get_or_init(|| {
        let fallback = if cfg!(target_os = "windows") {
            "10.0.26100"
        } else if cfg!(target_os = "macos") {
            "24.0.0"
        } else {
            "6.6.0"
        };
        let raw = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return fallback.to_string();
        }
        trimmed.split('-').next().unwrap_or(trimmed).to_string()
    })
}

/// The desktop client's numeric `clienttype`: 35 on Linux, 21 on macOS, 8 on Windows.
fn desktop_client_type() -> &'static str {
    if cfg!(target_os = "macos") {
        "21"
    } else if cfg!(target_os = "windows") {
        "8"
    } else {
        "35"
    }
}

/// A fresh `logid`: base64 of `"<unix seconds>,<random>"`, regenerated per request.
fn fresh_logid() -> String {
    use base64::Engine;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let mut rand = [0u8; 4];
    let _ = getrandom::fill(&mut rand);
    let n = u32::from_le_bytes(rand);
    base64::engine::general_purpose::STANDARD.encode(format!("{ts},{n}"))
}

/// Session cookie the whole API authenticates with.
pub const SESSION_COOKIE: &str = "ndus";
/// Feeds the login `prand` digest; set before login completes.
pub const BROWSER_ID_COOKIE: &str = "browserid";

/// One base host. Passport lives under it rather than on its own subdomain.
///
/// The live server can move this via a 302 or a `region-domain-prefix` header, so it is a field and
/// not a constant.
#[derive(Debug, Clone)]
pub struct Endpoints {
    pub host: Url,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            host: Url::parse("https://www.terabox.com").expect("static url"),
        }
    }
}

impl Endpoints {
    fn at(&self, path: &str) -> Url {
        self.host.join(path).expect("static path")
    }

    /// HTML page whose `templateData` script carries `pcftoken`, `csrf`, `bdstoken`, `jsToken`.
    pub fn bootstrap(&self) -> Url {
        self.at("wap/outlogin/login")
    }

    /// **confirmed** — returns `{code:0,data:{pp1,pp2}}`, the AES-wrapped RSA public key.
    pub fn getpubkey(&self) -> Url {
        self.at("passport/getpubkey")
    }

    /// Reports whether the account needs a challenge, and hands back the login's `seval`/`random`.
    pub fn prelogin(&self) -> Url {
        self.at("passport/prelogin")
    }

    /// Submits the wrapped password. Returns the session cookie on success.
    pub fn login(&self) -> Url {
        self.at("passport/login")
    }

    /// **confirmed shape** — validates the current session and can redirect the host by region.
    pub fn check_login(&self) -> Url {
        self.at("api/check/login")
    }

    /// Account metadata (`records[0].{uname,nick_name,...}`) for a `user_list=[<uk>]` query.
    pub fn user_getinfo(&self) -> Url {
        self.at("api/user/getinfo")
    }

    /// Product tier. `api/quota` carries no vip field, so membership is a separate call:
    /// `?method=query` answers `{error_code:0,data:{member_info:{is_vip,...}}}`.
    pub fn membership(&self) -> Url {
        self.at("rest/2.0/membership/proxy/user")
    }

    /// **confirmed live** — saves chosen share `fs_id`s into the logged-in drive. Form body:
    /// `shareid`, `from` (the sharer's uk), `to` (destination folder), `path`, `fsidlist` as a JSON
    /// array. Answers `{"errno":0}` when the copy lands.
    pub fn share_transfer(&self) -> Url {
        self.at("share/transfer")
    }

    /// **confirmed live** — creates a share link for drive paths. Rides the *web* params
    /// (`web_query()`) on a plain session: share **creation** is not behind the verify gate that
    /// `share/transfer` sits behind — the gate is on *taking*, not *giving*. Form body:
    /// `schannel` (0 public, 4 password-protected), `channel_list=[0]`, `period` in days
    /// (0 forever), `path_list` as a JSON array of drive paths, `fid_list` as a JSON array of
    /// fs_ids, then `public=1` — or, when `schannel=4`, `pwd=<4 alphanumerics>` instead.
    /// Answers `{errno:0, link, shorturl, shareid, expiretime}`; `errno 108` is the content
    /// filter refusing the share, `errno 443` a withdrawn sharing feature.
    /// (`share/set` is the older spelling: a POST answers 405, a GET a 404 page.)
    pub fn share_pset(&self) -> Url {
        self.at("share/pset")
    }

    /// **confirmed live** — the drive's file operations. `opera` in the query (`delete`), a JSON
    /// array of paths in the form body under **`filelist`** (a `target` body answers `errno 2`),
    /// `async=2` for the delete. Gated like the share writes: web-dressed calls answer
    /// `errno 450016 "need verify"`, desktop-dressed ones answer `errno 0` with a `taskid`.
    pub fn filemanager(&self) -> Url {
        self.at("api/filemanager")
    }

    /// The first call of an upload, and the one that says *where* the bytes go: the answer names an
    /// upload host distinct from the API host.
    ///
    /// Not optional. `POST` to `api/upload` and to `rest/2.0/pcs/superfile2` on the session's own
    /// host are both answered `405 Not Allowed` by the front end (live-confirmed) — the path exists,
    /// the API host simply does not take file bodies.
    pub fn locateupload(&self) -> Url {
        self.at("rest/2.0/pcs/file")
    }

    /// **confirmed live** — a direct download link for one shared file, with no save-to-drive:
    /// query `scene=&bdstoken=&shareid&type=dlink&sign=<share sign>&timestamp=<share timestamp>
    /// &need_speed=0` plus the desktop common params, form body `product=share&uk=<sharer>
    /// &fid_list=[<fsid>]&primaryid=<shareid>`. Answers `{errno:0, dlink, file_info:{size,
    /// filename}}`; the dlink carries its own signature and lives ~600 s. The `sign`/`timestamp`
    /// pair comes from `shorturlinfo` — which only hands it to a caller carrying a `browserid`
    /// cookie (live-confirmed: 8/8 with, ~2/5 without) — and `errno 112` means it went stale:
    /// refetch and replay. Several fsids in one ask answer a ZIP bundle instead of per-file
    /// links, so the client asks one file at a time. Web-dressing params draw `errno 400310
    /// "need verify_v2"` even with a fresh sign; the desktop params clear it.
    pub fn share_download(&self) -> Url {
        self.at("share/download")
    }

    /// Paginated directory listing of the authenticated drive. Unconfirmed.
    pub fn list(&self) -> Url {
        self.at("api/list")
    }

    /// **confirmed live** — paginated recycle-bin listing of the authenticated drive:
    /// query `web_query()` + `dir=/`, `num` (up to 100), `page` (1-based), `order=time`, `desc=1`.
    /// Answers `{errno: 0, list: [...], total: 0}` (`total` is always `0` on the live server, so
    /// pagination checks short/empty/stuck pages instead of trusting `total`).
    pub fn recycle_list(&self) -> Url {
        self.at("api/recycle/list")
    }

    /// **shape confirmed** — restore recycle-bin items by `fs_id`: POST with query
    /// `web_query()` + `bdstoken=""` + `async=1`, urlencoded form `fidlist=[<fs_id>,...]`.
    pub fn recycle_restore(&self) -> Url {
        self.at("api/recycle/restore")
    }

    /// **shape confirmed** — permanently delete recycle-bin items by `fs_id`: POST with
    /// query `web_query()` + `bdstoken=""`, urlencoded form `fidlist=[<fs_id>,...]`.
    pub fn recycle_delete(&self) -> Url {
        self.at("api/recycle/delete")
    }

    /// **shape confirmed** — empty the account's recycle bin: POST with query
    /// `web_query()` + `bdstoken=""` + `async=1` and empty form body.
    pub fn recycle_clear(&self) -> Url {
        self.at("api/recycle/clear")
    }

    /// **confirmed live** — paginated list of share links created by the authenticated account:
    /// `share/teratransfer/sharelist` with `web_query()`, `page` (1-based), `page_size`. Answers
    /// `{errno: 0, data: {Page, Total, share_list: [...]}}`.
    pub fn share_record(&self) -> Url {
        self.at("share/teratransfer/sharelist")
    }

    /// **shape confirmed** — cancel/revoke created share links by `share_id`: POST with
    /// query `web_query()` + `bdstoken=""`, urlencoded form `shareid_list=[<share_id>,...]`.
    pub fn share_cancel(&self) -> Url {
        self.at("share/cancel")
    }

    /// Name search of the authenticated drive, one folder or the whole tree. **Live-confirmed**:
    /// query `key`, `dir`, `recursion=1|0`, `num`, `page` (1-based), `order=time`, `desc=1`;
    /// answers `{errno, has_more, list:[…]}` with api/list-shaped entries, `has_more == 1`
    /// meaning another page exists. No `jsToken` is demanded. Live caveats: global time
    /// ordering is not honored and pagination shifts between runs (the walk dedupes by path);
    /// `errno 31034` is freq control after a burst, and it arrives as an `errno` inside an HTTP
    /// `200`, so the wire's retry table is what sees it (see `WireClient::page_pace`).
    pub fn search(&self) -> Url {
        self.at("api/search")
    }

    /// **confirmed** — share metadata (expiry, file count) and the first entry. Needs a
    /// `browserid` cookie: without one it answers `errno 400210`, and the shorturl is passed
    /// *with* its leading `1`.
    pub fn shorturlinfo(&self) -> Url {
        self.at("api/shorturlinfo")
    }

    /// **shape confirmed** — registers the web browser's `browserId` with this desktop
    /// client's `deviceId` before redeeming a `terabox://transfer/?browserid=…&seq=…` ticket.
    /// Query: `desktop_query()` + `browserId=<browserid>&deviceId=<devuid>`.
    pub fn invoker_register(&self) -> Url {
        self.at("api/invoker/register")
    }

    /// **shape confirmed** — redeems a `terabox://transfer/?browserid=…&seq=…` ticket
    /// queued by the web page's Download button. Query: `desktop_query()` +
    /// `browserid=<browserid>&deviceId=<devuid>&seq=<seq>`. Answers `{errno:0, info:"<json>"}`
    /// where `info` holds either `download_self_items` or DES-ECB-encrypted `download_share_items`.
    pub fn invoker_ack(&self) -> Url {
        self.at("api/invoker/ack")
    }

    /// **shape confirmed** — enumerates a share folder queued through an invoker ticket
    /// without `shorturlinfo` or `share/list`. POST with query `start=<start>&limit=<limit>` +
    /// `desktop_query()` + `timestamp=<ts>&sign=<HMAC-SHA1>`, header `X-Download-From: baiduyun`,
    /// and body `<context>`. Answers `{errno:0, list:[{isdir, path, fs_id, size, md5, isenum,
    /// resource_type, dlink, context}, …]}`.
    pub fn sharedownload(&self) -> Url {
        self.at("api/sharedownload")
    }

    /// **confirmed** — contents of a share, anonymously. The shorturl here is the code *without*
    /// the leading `1`; passing it with the `1` is rejected as `errno 105`, which reads like a dead
    /// link but is a spelling mistake.
    pub fn share_list(&self) -> Url {
        self.at("share/list")
    }

    /// Unlocks a password-protected share before any read of it. Unconfirmed-live from here: the
    /// web params
    /// plus `surl` — the code *without* its leading `1`, the `share/list` spelling — in the
    /// query, `pwd` in the form body. Answers `{errno:0, randsk}` and sets the unlock cookie;
    /// `errno -12`/`-9` is a wrong password, `-62` demands the share-password image captcha
    /// (`api/getcaptcha?prod=shareverify`), which v1 reports rather than answers.
    pub fn share_verify(&self) -> Url {
        self.at("share/verify")
    }

    /// **confirmed** — the download link for a drive file, keyed by its path: `target` is a JSON
    /// array of paths and the answer is `info[0].dlink|md5|size`. `api/list` carries no `dlink` of its
    /// own, so the link has to be asked for separately. A missing path answers HTTP 200 with
    /// `{"errno":12,"info":[{"errno":-9}]}`. The returned link needs the session's UA, cookie and
    /// referer: fetched bare it answers `error_code:302`. These links carry `expires=8h` and a
    /// `FDtAER…` sign; this is the sole active drive mint ([`Endpoints::download`] is kept
    /// alongside it as protocol reference, not wired into `ops`).
    pub fn filemetas(&self) -> Url {
        self.at("api/filemetas")
    }

    /// **confirmed live 2026-11-27** — the signed-mint handout: web common params plus the session
    /// cookie, answering `data:{username, uk, user_country, loginstate, upload, task_key, task_time,
    /// flag, sign1, sign2, sign3, timestamp}`. `sign2` is RC4 as **JavaScript source**;
    /// [`crate::wire::crypto::home_info_sign`] implements it as a standalone reference primitive.
    pub fn home_info(&self) -> Url {
        self.at("api/home/info")
    }

    /// **confirmed live 2026-11-27** — the signed drive mint (protocol reference; not
    /// wired into `ops`, where [`Endpoints::filemetas`] handles all drive links): GET with `uk`,
    /// `fidlist=[<fs_id>]`, `type=dlink`, `primaryid=<fs_id>`, `vip`, `need_speed=0`, and the
    /// `sign`/`timestamp` pair from [`Endpoints::home_info`]; answers `errno 0` with
    /// `dlink:[{fs_id, dlink}]` + `file_info:{size, filename}`. Constraints: **web params only**
    /// (desktop dressing answers `errno 2`), a stale or wrong digest answers **`errno 113`**,
    /// sending `src=` (the AI page's `cardholder`) answers `errno 0` with an **empty** `dlink[]`,
    /// and the links are shorter-lived than `filemetas`' (`expires=1h` vs `8h`).
    pub fn download(&self) -> Url {
        self.at("api/download")
    }

    /// Storage quota and product tier. Unconfirmed.
    pub fn quota(&self) -> Url {
        self.at("api/quota")
    }

    /// **confirmed live** — creates a drive folder (form: `path`, `isdir=1`, `size=0`,
    /// `method=post`) with `?a=commit` in the query. Answers `errno 0` with the new entry, or
    /// `-8` when the path already exists, which callers treat as success.
    ///
    /// The same endpoint finalises a chunked file upload when the form carries `uploadid` and a
    /// `block_list` of per-block digests instead of `isdir`.
    pub fn create(&self) -> Url {
        self.at("api/create")
    }

    /// Single-request upload of a whole file: multipart `POST` with the bytes under `file` and the
    /// destination carried in the query (`path`, `filename`, `size`, `method=post`,
    /// `type=netdisk`, `ondup`). The answer is the new
    /// entry, so a caller gets `fs_id` and `path` back in one round trip. Used for files small
    /// enough that a lost connection costs less than the machinery to resume it.
    pub fn upload(&self) -> Url {
        self.at("api/upload")
    }

    /// Where an upload's blocks are POSTed, once `locateupload` has named the host to POST them to.
    /// Query `app_id`, `method=upload`, `type=netdisk`, `path`, `uploadid`, `partseq`, `partoffset`,
    /// with the bytes as a multipart `Filedata` part; the answer carries `block_list`, the digest the
    /// server computed for the block it just took, and those digests are what `api/create?a=commit`
    /// later re-presents.
    pub fn superfile2(&self) -> Url {
        self.at("rest/2.0/pcs/superfile2")
    }

    /// The step that opens an upload and issues the id every later request names. `POST` with `path`,
    /// `size`, `type`, `ondup` and the file's own `block_list` of digests; the answer carries the
    /// `uploadid`, and — if the drive already holds some of those blocks — which ones.
    ///
    /// Not a skippable optimisation: a block POST with an empty `uploadid` is answered
    /// `400 error_code 31023 "param error"` (live-confirmed), so the id has to come from here.
    pub fn precreate(&self) -> Url {
        self.at("api/precreate")
    }

    /// The desktop client's common query params — the dressing that opens the share-write gate.
    ///
    /// Live-confirmed: `share/transfer` refuses every web-style session with `errno 400810
    /// "need verify_v2"`, and accepts the identical request once these ride the query:
    /// `clienttype=35`, the app's `channel` (`<Os>_<kernel>_Uniyunguanjia_netdisk_00000000`),
    /// `version=1.49.5.183`, a self-generated `devuid` (never registered — a mutated one works
    /// too), `vip`, a fresh base64 `logid`, `lang=en` — alongside the desktop UA and the
    /// session cookie.
    ///
    /// `vip` is the account's own tier flag (0 free; the logged-in account's vip_flag). The server
    /// does not trust it for entitlements — a client-claimed
    /// `vip=1` left `quantity_limit` at 20 on a free account (live-confirmed) — so this is
    /// honest mimicry, not a lever.
    pub fn desktop_query(&self, devuid: &str, vip: u8) -> Vec<(&'static str, String)> {
        vec![
            ("clienttype", desktop_client_type().to_string()),
            (
                "channel",
                format!(
                    "{}_{}_Uniyunguanjia_netdisk_00000000",
                    os_name(),
                    kernel_release()
                ),
            ),
            ("version", DESKTOP_VERSION.to_string()),
            ("devuid", devuid.to_string()),
            ("vip", vip.to_string()),
            ("logid", fresh_logid()),
            ("lang", "en".to_string()),
        ]
    }

    /// **confirmed live** — the anti-bot drag challenge ("dragdrop"). Query: `type=dragdrop`,
    /// `lang`, `platform=web`, optional `relation_logid` (the blocked request's id), `_t` as a
    /// cache-buster. Answers `{errno:0,data:{challenge_id, master_image, master_width,
    /// master_height, tile_image, tile_width, tile_height, tile_x, tile_y}}` with both images as
    /// base64 data URLs — the master carries the drawn gap, the tile is the piece that fits it,
    /// `(tile_x, tile_y)` is where the tile starts. `errno 460` is the rate limit and carries
    /// `data.antimainExpireSecond`. Served by the regional hosts too (1024terabox, live-checked).
    pub fn captcha_slide(&self) -> Url {
        self.at("captcha/getslide")
    }

    /// **confirmed live** — answers the challenge. Urlencoded form: `challenge_id`, `delta_x`,
    /// `delta_y` (image-pixel displacement of the tile to the gap), `type=dragdrop`, `lang`,
    /// `platform`. Success is `{errno:0,data:{capt_token, expire}}` plus a `captcha_ticket`
    /// cookie (30 min, bound to the client IP); `errno 2` consumed the challenge and means
    /// fetch a fresh one. The urlencoded form is accepted identically (live-verified, as is a GET
    /// spelling under the desktop UA).
    pub fn captcha_check(&self) -> Url {
        self.at("captcha/checkslide")
    }

    /// The parameters the web API repeats on every call. Passport calls carry theirs in the form
    /// body instead, so they take no query of their own.
    pub fn web_query(&self) -> Vec<(&'static str, String)> {
        vec![
            ("app_id", APP_ID.to_string()),
            ("channel", CHANNEL.to_string()),
            ("web", WEB.to_string()),
            ("clienttype", CLIENT_TYPE.to_string()),
        ]
    }
}

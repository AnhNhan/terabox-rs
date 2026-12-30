//! The single failure taxonomy shared by every face of the client.
//!
//! Variants name themselves so the CLI's exit-code map and the JSON `error.kind` field are
//! derived, not duplicated. Numbers live in the binary; this enum stays free to grow.

use thiserror::Error;

/// The advice a freq-control refusal earns, and the only place its figure is written: a refusal
/// that outlived the waits is worth re-running **in about a minute**, because that is what the
/// window measured — a whole-drive folders-only walk closed it, and every later search ask, single
/// page or capped, stayed refused for 51 s and answered at 65 s (`architecture.md`, *Live-confirmed*
/// vs still assumed*). The figure is a measurement on one account at one moment, not a server-
/// supplied expiry, so it is stated as advice and never acted on as a deadline.
pub const RATE_LIMIT_HINT: &str = "the throttle is on the account, not the path: the window measured \
    live lasted about a minute, so re-run the command in ~60s";

#[derive(Debug, Error)]
pub enum TeraBoxError {
    #[error("not authenticated")]
    AuthRequired,
    /// Accounts are registered but none is active, and nothing named one. Its own variant rather
    /// than `AuthRequired` because the next step differs — logging in adds an account the user may
    /// already have — but it keeps `AuthRequired`'s exit code, so a caller that treats "nothing to
    /// act as" as 3 does not change behaviour.
    #[error("no active account ({0} registered)")]
    NoActiveAccount(usize),
    /// A profile the user named — with `--account`, `TERABOX_ACCOUNT`, `auth switch` or `auth
    /// logout` — that is not registered.
    #[error("no such account: {0}")]
    NoSuchAccount(String),
    /// The config file is the single-account shape this format replaced. Refused rather than
    /// migrated: see `Config::load`.
    #[error("config format changed: {0} holds one `[account]` block")]
    ConfigFormat(String),
    /// `--as NAME` names a profile that holds a *different* account, and `--force` was not passed.
    /// Guarding the name rather than the identity is the point: a mistyped `--as` must not quietly
    /// log the user out of another profile. Re-login over the same identity is not this error — that
    /// is how a dead session gets refreshed.
    #[error("account {0} already holds {1}")]
    ProfileExists(String, String),
    #[error("session expired")]
    AuthExpired,
    #[error("credentials rejected")]
    WrongPassword,
    /// A challenge the client could not clear headlessly: the login flow's code/captcha gate,
    /// or a protected share's `share/verify` demanding the image captcha
    /// (`api/getcaptcha?prod=shareverify`). The variant carries no payload; the refusal site
    /// names which challenge it was on the log.
    #[error("verification challenge could not be completed")]
    ChallengeUnresolvable,
    /// The anti-bot drag challenge ran out of attempts: every answer was refused, or the
    /// challenges were rate-limited. Separate from `ChallengeUnresolvable` because there is no
    /// code a user could type to finish it — it either works on a retry later or the challenge
    /// protocol moved.
    #[error("anti-bot challenge could not be solved")]
    CaptchaUnsolved,
    #[error("share password incorrect")]
    SharePasswordWrong,
    #[error("share has expired")]
    ShareExpired,
    #[error("share link was removed")]
    ShareRemoved,
    /// The server does not recognize the link at all (`errno 105`): a typo, a truncated paste,
    /// or a made-up code. Split from `ShareRemoved`, which is a real share that went away.
    #[error("share link is not valid")]
    ShareLinkInvalid,
    /// The server's share *write* endpoints demand the desktop client's request dressing — the
    /// common params (`clienttype`/`channel`/`version`/`devuid`/`logid`, see
    /// `wire::endpoints::desktop_query`) — and can stack an anti-bot challenge on top. The client
    /// presents the dressing and answers the challenge (see the `captcha` module); this error
    /// means a save was refused *with all of that in place*, i.e. an account- or server-side gate
    /// beyond the reproduced desktop behaviour, not the normal path.
    #[error("share download needs a desktop-verified session")]
    ShareVerifyRequired,
    #[error("file no longer exists")]
    FileGone,
    /// Drive paths a command named that the drive does not hold. Carries the names because a
    /// command given several paths has to say which ones it could not find — `FileGone`'s
    /// path-less message would leave the user guessing which of their arguments was the bad one.
    #[error("no such drive path: {0}")]
    NoSuchPath(String),
    /// A folder was asked for without saying so. Kept separate from `FileGone`-class reasons because
    /// nothing went wrong: the answer was a directory and fetching one is opt-in.
    #[error("{0} is a folder")]
    NeedsRecursive(String),
    /// The source is the drive root. Refused even with `-r`, because one flag away from that is a
    /// whole-drive pull requested by accident.
    #[error("{0} is the whole drive")]
    DriveRoot(String),
    #[error("storage quota exhausted")]
    QuotaExceeded,
    /// A drive path already holds a file and the command did not say what to do about it. Raised
    /// before any byte is sent, so refusing costs nothing.
    ///
    /// Separate from `ProfileExists`-class refusals because the collision is in the user's drive
    /// rather than in this install's config, and the fix is a choice about *their* file: replace it,
    /// or send it somewhere else.
    #[error("{0} already exists in the drive")]
    TargetExists(String),
    /// A destructive command with no `--yes` and no terminal to ask on. Its own variant rather
    /// than `Internal` because the fix is a flag: a script has to be able to tell "you did not
    /// authorise this" apart from "the client broke", and the JSON face has to say so too.
    #[error("refusing to delete with no terminal to ask on: pass --yes")]
    ConfirmationRequired,
    #[error("account limit reached: {0}")]
    AccountCapReached(String),
    /// A non-JSON or transport-level failure: the HTTP status plus a capped one-line body view, so
    /// an HTML error page is never mistaken for an API `errno`.
    #[error("http {status}: {snippet}")]
    HttpStatus { status: u16, snippet: String },
    #[error("network failure")]
    Network(#[from] reqwest::Error),
    /// A download connection went silent: not one byte arrived for the whole idle window, so
    /// the socket is presumed stuck open — dead but never closed. Named apart from `Network`
    /// because it is the client's own watchdog firing, not the transport reporting an error;
    /// both are retryable by re-minting the link.
    #[error("download stalled: no data for {idle_secs}s")]
    Stalled { idle_secs: u64 },
    /// The run was stopped by its caller — Ctrl+C, a Cancel button — not by anything going wrong.
    /// Its own variant because a cancelled run must name itself on every face: rendering it as a
    /// failure would blame the service for a choice the user made. The bytes already on disk are
    /// kept exactly as a killed run leaves them, so the partial stays resumable.
    #[error("cancelled")]
    Cancelled,
    #[error("local storage failure: {0}")]
    Storage(String),
    /// Freq control: the server refused to serve this account *right now*, and the client's own
    /// waits did not outlast the refusal. Named apart from `Server` because the code is known —
    /// `Server` means "unmapped", and a message that opens by denying the mapping it just made
    /// ("unmapped server response: api/search is rate-limited") teaches the reader to distrust the
    /// message. `waited_secs` is what the client already spent retrying before handing the failure
    /// over, so "wait a bit" is a fact about a shared limit rather than a shrug. `retry_after_secs`
    /// is the server's own figure when it deigns to give one (`antimainExpireSecond`).
    #[error(
        "{endpoint} is rate-limited (errno {errno}){}{}",
        if *waited_secs > 0 { format!("; waited {waited_secs}s and retried") } else { String::new() },
        match retry_after_secs {
            Some(secs) => format!("; the server says to wait {secs}s"),
            None => String::new(),
        },
    )]
    RateLimited {
        endpoint: String,
        errno: i64,
        waited_secs: u64,
        retry_after_secs: Option<u64>,
    },
    /// The server answered with a code the client does not know. Kept as its own variant on
    /// purpose: an unmapped errno must stay visible rather than be guessed into a kind, so the
    /// first `--wire-dump` is what replaces the table (see *Absorbing API drift*).
    #[error("unmapped server response (errno {errno}): {message}")]
    Server { errno: i64, message: String },
    #[error("internal error: {0}")]
    Internal(String),
}

impl TeraBoxError {
    /// Stable identifier for `--json` and MCP consumers.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::AuthRequired => "AuthRequired",
            Self::NoActiveAccount(_) => "NoActiveAccount",
            Self::NoSuchAccount(_) => "NoSuchAccount",
            Self::ProfileExists(..) => "ProfileExists",
            Self::ConfigFormat(_) => "ConfigFormat",
            Self::AuthExpired => "AuthExpired",
            Self::WrongPassword => "WrongPassword",
            Self::ChallengeUnresolvable => "ChallengeUnresolvable",
            Self::CaptchaUnsolved => "CaptchaUnsolved",
            Self::SharePasswordWrong => "SharePasswordWrong",
            Self::ShareVerifyRequired => "ShareVerifyRequired",
            Self::ShareExpired => "ShareExpired",
            Self::ShareRemoved => "ShareRemoved",
            Self::ShareLinkInvalid => "ShareLinkInvalid",
            Self::FileGone => "FileGone",
            Self::NoSuchPath(_) => "NoSuchPath",
            Self::NeedsRecursive(_) => "NeedsRecursive",
            Self::DriveRoot(_) => "DriveRoot",
            Self::QuotaExceeded => "QuotaExceeded",
            Self::TargetExists(_) => "TargetExists",
            Self::ConfirmationRequired => "ConfirmationRequired",
            Self::AccountCapReached(_) => "AccountCapReached",
            Self::HttpStatus { .. } => "HttpStatus",
            Self::Network(_) => "Network",
            Self::Stalled { .. } => "Stalled",
            Self::Cancelled => "Cancelled",
            Self::Storage(_) => "Storage",
            Self::RateLimited { .. } => "RateLimited",
            Self::Server { .. } => "Server",
            Self::Internal(_) => "Internal",
        }
    }

    /// What the user can do next, when there is a next step.
    pub fn hint(&self) -> Option<&'static str> {
        match self {
            Self::AuthRequired => Some("run `terabox auth login`"),
            Self::NoActiveAccount(_) => Some(
                "choose one with `terabox auth switch <name>`, or name it per command with --account",
            ),
            Self::ProfileExists(..) => Some(
                "re-login with --force to replace that account's session, or choose a free name",
            ),
            Self::NoSuchAccount(_) => Some("see the registered names with `terabox auth list`"),
            Self::ConfigFormat(_) => Some(
                "the one-account config was replaced by named profiles; re-create it with \
                 `terabox auth login --as <name>`",
            ),
            Self::AuthExpired => Some("run `terabox auth login` again"),
            Self::WrongPassword => Some("check the account email and password"),
            Self::ChallengeUnresolvable => {
                Some("answer the challenge with `terabox auth login --code <code>`")
            }
            Self::CaptchaUnsolved => Some(
                "wait a minute and run the command again; if it keeps failing, the challenge \
                 protocol may have changed",
            ),
            Self::SharePasswordWrong => Some("pass the share password with --password"),
            Self::ShareVerifyRequired => Some(
                "the server refused the share save despite the desktop request dressing and the \
                 built-in anti-bot challenge; a workaround is to save the file in the official \
                 app and `terabox get` it from your drive",
            ),
            Self::ShareLinkInvalid => Some(
                "check the link for typos or a cut-off paste, or ask the sharer to send it again",
            ),
            Self::ShareExpired | Self::ShareRemoved => {
                Some("this link cannot be recovered; ask the sharer for a new one")
            }
            // Split from the share reasons because `get` raises it for a drive path that simply does
            // not exist, where "ask the sharer" would send the user off to blame somebody else.
            Self::FileGone => {
                Some("no file at that path; re-check it with `terabox ls` or `terabox link`")
            }
            Self::NoSuchPath(_) => Some("re-check the spelling with `terabox ls`"),
            Self::QuotaExceeded => Some("free space in the drive, or choose another target folder"),
            Self::TargetExists(_) => Some(
                "pass --force to upload anyway and let the drive keep both (it renames the \
                 arrival), rename it locally before uploading, or choose another target folder \
                 with --to",
            ),
            Self::ConfirmationRequired => Some(
                "re-run with --yes to delete without being asked; on a terminal the command \
                 names every path and asks first",
            ),
            Self::NeedsRecursive(_) => Some("descend into a folder with -r/--recursive"),
            Self::DriveRoot(_) => Some(
                "name a folder inside the drive; --allow-root exists for `get` only — a \
                 whole-drive delete is refused outright",
            ),
            Self::RateLimited { .. } => Some(RATE_LIMIT_HINT),
            Self::HttpStatus { .. } => Some(
                "the endpoint path or request headers changed; re-run with --wire-dump and file the transcript",
            ),
            Self::Stalled { .. } => Some(
                "the download edge stopped sending; re-run the command — the transfer resumes \
                 from its partial with a fresh link",
            ),
            Self::Cancelled => Some(
                "the bytes already on disk are kept; re-run the command to resume from them and \
                 finish the transfer",
            ),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, TeraBoxError>;

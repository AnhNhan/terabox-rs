//! The human face of the client. No business logic lives here: everything routes through `ops`.

mod captcha;
mod mcp;
mod progress;
mod prompt;
mod render;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use terabox_core::CancellationToken;
use terabox_core::config::Paths;
use terabox_core::error::{Result, TeraBoxError};
use terabox_core::ops::{
    AccountStatus, CopyReport, CreatedShare, DeleteReport, DryRunAction, DryRunDirection,
    DryRunReport, DupesReport, FolderCount, Kind, LoginStep, MkdirReport, MoveReport, Ops,
    RenameReport, Report, SearchReport, ShareCancelReport, ShareListReport, ShareSaveReport,
    TrashClearReport, TrashDeleteReport, TrashEntry, TrashRestoreReport,
};
use terabox_core::session::challenge::ChallengeKind;
use terabox_core::share::{ShareEntry, ShareInfo};
use terabox_core::transfer;
use terabox_core::wire::redact::mask_identity;

/// The unofficial status and risk notice, stated where users see it.
const NOTICE: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " — unofficial client, not affiliated with TeraBox; built against its undocumented web API; use at your own risk (",
    env!("CARGO_PKG_REPOSITORY"),
    ")"
);

#[derive(Parser)]
#[command(
    name = "terabox",
    version = NOTICE,
    about = "Move files in and out of a TeraBox drive",
    after_help = concat!("Repository: ", env!("CARGO_PKG_REPOSITORY"))
)]
struct Cli {
    /// Machine-readable output instead of prose.
    #[arg(long, global = true)]
    json: bool,
    /// Append sanitized request/response pairs to PATH, for filing a live run as a fixture.
    #[arg(long, global = true, value_name = "PATH")]
    wire_dump: Option<PathBuf>,
    /// Account profile to act as — the "switchable by name" of the multi-account contract, so a
    /// browser-imported profile is selected exactly like a logged-in one. Omitted: `TERABOX_ACCOUNT`,
    /// then the active profile set by `terabox auth switch`. Read here rather than in core, so this
    /// layer keeps one rule: the named profile, else the active one.
    #[arg(long, global = true, value_name = "NAME", env = "TERABOX_ACCOUNT")]
    account: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sign in and inspect the session.
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// List a folder of the signed-in drive.
    ///
    /// A folder this install listed within the last ten minutes is answered from the read cache and
    /// nothing is asked. One listed between ten minutes and a month ago is answered from the cache
    /// and asked live: the cached rows first with their age, the drive's answer after, then what the
    /// two differ by. Older than a month, or never listed, it is the live listing alone — the cache
    /// never answers instead of the drive except inside that ten-minute tier.
    Ls {
        /// Drive path to list; a leading slash is added when omitted.
        #[arg(default_value = "/")]
        path: String,
        /// Maximum entries to return.
        #[arg(long, default_value_t = 200)]
        limit: u32,
        /// Ask the drive and show nothing else: skip the cached listing, and let the ask overwrite
        /// it. The one flag that opts out of the cache on a command that would otherwise use it.
        #[arg(long)]
        live: bool,
    },
    /// Read-cache hygiene: what this install remembers of the drive, and how to make it forget.
    Cache {
        #[command(subcommand)]
        action: CacheAction,
    },
    /// Search the signed-in drive by name.
    ///
    /// Recursive under --dir (the whole drive by default); --no-recursion limits the ask to
    /// that one folder. The walk is bounded (10 pages of 100 entries) and a capped answer
    /// says which bound stopped it, so a partial result never reads as the whole truth.
    Search {
        /// The name text to search for.
        #[arg(value_name = "KEY")]
        key: String,
        /// Drive folder to search under; a leading slash is added when omitted.
        #[arg(long, value_name = "PATH", default_value = "/")]
        dir: String,
        /// Search only the named folder, not the folders beneath it.
        #[arg(long)]
        no_recursion: bool,
        /// Restrict matches to folders. The walk keeps asking until it holds --limit
        /// folders or the request budget runs out, so a file-heavy drive costs more
        /// pages, never a false "that's all".
        #[arg(long)]
        folders_only: bool,
        /// Maximum matches to return.
        #[arg(long, default_value_t = 200)]
        limit: u32,
        /// Ask the drive and show nothing else: skip the rows derived from cached listings, and let
        /// the walk's own answer stand alone.
        #[arg(long)]
        live: bool,
    },
    /// Fetch one or more drive files or share links, or folder trees with -r.
    Get {
        /// Drive path or share link to download; a leading slash is added when omitted for drive
        /// paths. An `http(s)` argument is read as a share link. Several are allowed.
        #[arg(required = true, num_args = 1.., value_name = "SOURCE")]
        sources: Vec<String>,
        /// Directory to write into. Defaults to the configured target dir, then the working one.
        #[arg(long, value_name = "DIR")]
        to: Option<PathBuf>,
        /// Re-fetch over a file that is already complete.
        #[arg(long)]
        force: bool,
        /// Fetch a folder's files. A folder is refused without this.
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Let the source be the drive root. Only means something with -r: the two flags together are
        /// what can ask for the whole drive.
        #[arg(long)]
        allow_root: bool,
        /// Folder levels to descend beneath the source. Unbounded by default.
        #[arg(long, value_name = "N")]
        depth: Option<usize>,
        /// Files to fetch at once. This bounds concurrent transfers, not queued jobs, so a folder of
        /// thousands of files cannot become thousands of open connections. Defaults to 4 on free or
        /// unknown accounts and 24 on premium accounts.
        #[arg(long, value_name = "N")]
        concurrency: Option<usize>,
        /// Count the whole tree before fetching so the bar's totals are exact from the first tick.
        /// Costs every listing up front and holds the job list, which is why it is opt-in.
        #[arg(long)]
        pre_count: bool,
        /// Fetch each large file in this many byte spans at once. Only raises throughput if the
        /// server's ceiling is per connection rather than per file.
        #[arg(long, value_name = "N", default_value_t = terabox_core::ops::DEFAULT_SPANS)]
        spans: usize,
        /// Drive folder a share's files are staged into (share downloads save to the drive before
        /// they can pull; the copy is deleted again once the download completed). Omitted: the active
        /// profile's `save_to`, then `/terabox-rs`.
        #[arg(long, value_name = "PATH")]
        save_to: Option<String>,
        /// Leave the staged drive copy of a share download behind instead of deleting it.
        #[arg(long)]
        keep_copy: bool,
        /// Do not answer the server's anti-bot drag challenge when a share save demands one. By
        /// default the challenge is solved headlessly (a puzzle, not a prompt) and the save is
        /// retried once; this flag lets the refusal stand instead.
        #[arg(long)]
        no_solve_captcha: bool,
        /// Password for a protected share link (4 letters/digits). Overrides a `?pwd=` embedded
        /// in the link. Only means something for an http(s) source.
        #[arg(long, value_name = "CODE", value_parser = parse_share_pwd)]
        password: Option<String>,
        /// Show what would be downloaded, skipped, created, or collide without writing files or minting links.
        #[arg(long)]
        dry_run: bool,
    },
    /// Inspect and prune transfers left incomplete.
    Transfers {
        #[command(subcommand)]
        action: TransfersAction,
    },
    /// Send local files or folders into a drive folder.
    Put {
        /// Local file or folder to upload. Several are allowed.
        #[arg(required = true, num_args = 1.., value_name = "SOURCE")]
        sources: Vec<PathBuf>,
        /// Drive folder to write into. Omitted means the drive root, and the report says so.
        /// Missing folders are created with their parents; folders the drive already holds are
        /// walked past, never re-created — asking this service to create an existing folder
        /// files a timestamped twin beside it.
        #[arg(long, value_name = "PATH")]
        to: Option<String>,
        /// Send even when the destination folder already holds that name with a different length.
        /// The drive keeps both files and renames the arrival; the report names the path the
        /// upload actually got. (The service offers no in-place replace: `ondup=overwrite` is
        /// accepted and ignored, live-confirmed.) A name the drive holds at the *same* length is
        /// skipped without this flag, so re-running a killed push finishes it rather than
        /// duplicating it.
        #[arg(long)]
        force: bool,
        /// Upload a folder's contents, reproducing its tree. A folder is refused without this.
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Files to upload at once. Bounds concurrent uploads, not queued files, so a folder of
        /// thousands cannot become thousands of open connections. Defaults to 4 on free or unknown
        /// accounts and 24 on premium accounts.
        #[arg(long, value_name = "N")]
        concurrency: Option<usize>,
        /// Show what would be uploaded, skipped, created, or collide without creating folders or sending bytes.
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete drive paths; a folder takes everything beneath it.
    ///
    /// The drive has no undo, so a terminal run asks first unless --yes says not to. `rm` is
    /// accepted as an alias.
    #[command(alias = "rm")]
    Del {
        /// Drive path to delete; a leading slash is added when omitted. Several are allowed.
        #[arg(required = true, num_args = 1.., value_name = "PATH")]
        paths: Vec<String>,
        /// Delete without asking. Obligatory when stdin is not a terminal, so a script or a pipe
        /// can never delete by accident — and never prompts where nobody can answer.
        #[arg(long)]
        yes: bool,
    },
    /// Create a drive folder, with any missing parents.
    ///
    /// A path the drive already holds is refused by name rather than created again: asking this
    /// service to create an existing folder files a timestamped twin beside it, so the refusal
    /// is the only answer that leaves the drive as it was.
    Mkdir {
        /// Drive path to create; a leading slash is added when omitted.
        path: String,
    },
    /// Rename a drive path in place, keeping its folder.
    ///
    /// The new name is a bare name — a slash would mean a different folder, which is a move
    /// (`mv`). A name the folder already holds is refused: the service offers no in-place
    /// replace, so a collision is named before anything changes rather than gambled on.
    Rename {
        /// Drive path to rename; a leading slash is added when omitted.
        path: String,
        /// The new bare name — no slashes; a different folder is a move.
        #[arg(value_name = "NAME")]
        newname: String,
    },
    /// Move one or more drive paths server-side.
    ///
    /// Coreutils semantics: if DEST is an existing folder, every source is moved inside it
    /// keeping its name. For a single source, a non-existent DEST is treated as the full target
    /// path (its parent folder must already exist). Collisions are refused before anything moves.
    /// `move` is accepted as an alias.
    #[command(alias = "move")]
    Mv {
        /// Drive paths to move followed by the destination (at least one source and a destination).
        #[arg(required = true, num_args = 2.., value_name = "PATH... DEST")]
        args: Vec<String>,
    },
    /// Copy one or more drive paths server-side.
    ///
    /// Coreutils semantics: if DEST is an existing folder, every source is copied inside it
    /// keeping its name. For a single source, a non-existent DEST is treated as the full target
    /// path (its parent folder must already exist). Collisions are refused before anything is
    /// copied. `copy` is accepted as an alias.
    #[command(alias = "copy")]
    Cp {
        /// Drive paths to copy followed by the destination (at least one source and a destination).
        #[arg(required = true, num_args = 2.., value_name = "PATH... DEST")]
        args: Vec<String>,
    },
    /// Create, list, cancel, or save share links.
    ///
    /// Several paths ride one link; every one is checked against the drive first, so a typo
    /// names itself instead of becoming a link missing a file.
    #[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
    Share {
        #[command(subcommand)]
        action: Option<ShareAction>,
        /// Drive path to share; a leading slash is added when omitted.
        #[arg(required = true, num_args = 1.., value_name = "PATH")]
        paths: Vec<String>,
        /// Days the link lives: 7, 30, or 0 for forever — the service's own three options.
        #[arg(long, value_name = "DAYS", default_value_t = 0)]
        period: u32,
        /// Protect the link with a 4-letter/digit access code instead of making it public.
        #[arg(long, value_name = "CODE", value_parser = parse_share_pwd)]
        password: Option<String>,
    },
    /// Save a share link's files directly into your drive without downloading locally.
    Save {
        /// Share link, `?surl=` form, or bare code. Any mirror domain works.
        link: String,
        /// Drive folder to save into. Defaults to the active profile's `save_to`, then `/terabox-rs`.
        #[arg(long, value_name = "PATH")]
        to: Option<String>,
        /// Password for a protected share link (4 letters/digits). Overrides `?pwd=`.
        #[arg(long, value_name = "CODE", value_parser = parse_share_pwd)]
        password: Option<String>,
        /// Do not answer the server's anti-bot drag challenge when a share save demands one.
        #[arg(long)]
        no_solve_captcha: bool,
    },
    /// Inspect, restore, permanently delete, or empty the account's recycle bin.
    Trash {
        #[command(subcommand)]
        action: TrashAction,
    },
    /// Count files, folders, and total bytes under a drive folder.
    Du {
        /// Drive path to measure; a leading slash is added when omitted.
        #[arg(default_value = "/")]
        path: String,
    },
    /// Find duplicate files (by exact size and MD5) in a drive folder.
    #[command(alias = "fdupes")]
    Dupes {
        /// Drive folder to scan; a leading slash is added when omitted.
        #[arg(default_value = "/")]
        path: String,
        /// Scan subfolders recursively.
        #[arg(short = 'r', long)]
        recursive: bool,
        /// Prompt for files to preserve in each duplicate set and delete the rest (fdupes -d).
        #[arg(short = 'd', long)]
        delete: bool,
        /// With --delete, preserve the first file in each set and delete the rest without prompting (fdupes -N / --noprompt).
        #[arg(short = 'N', long = "noprompt", alias = "yes")]
        noprompt: bool,
    },
    /// Read a share link without signing in.
    Link {
        /// Share link, `?surl=` form, or bare code. Any mirror domain works.
        link: String,
        /// Entries to preview per folder.
        #[arg(long, default_value_t = 5)]
        per_dir: u32,
        /// Folder levels to expand below the root.
        #[arg(long, default_value_t = 2)]
        depth: u32,
        /// Folder listings to make in total. Bounds the request count on a wide share; folders
        /// beyond it are marked `(not listed)` rather than left looking empty.
        #[arg(long, default_value_t = 40)]
        max_requests: u32,
        /// Password for a protected share (4 letters/digits). Overrides a `?pwd=` embedded in
        /// the link.
        #[arg(long, value_name = "CODE", value_parser = parse_share_pwd)]
        password: Option<String>,
        /// Walk the share tree deeply (per-dir=200, depth=64, max-requests=500) to report exact
        /// total file count and byte size.
        #[arg(long)]
        full: bool,
    },
    /// Print a shell completion script to stdout.
    ///
    /// `eval "$(terabox completions bash)"`, or save it where the shell loads it. Generated
    /// from this binary's own parser, so the script can never drift from the command tree it
    /// completes.
    #[command(alias = "completion")]
    Completions {
        /// Shell to write a script for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Serve the same operations over the Model Context Protocol, for agents and other programs.
    Mcp {
        #[command(subcommand)]
        action: McpAction,
    },
}

#[derive(Subcommand)]
enum McpAction {
    /// Speak MCP over stdio: stdout is JSON-RPC only, logs go to stderr. Launch it from an MCP
    /// client (or `terabox mcp serve` under a harness). Sign-in stays a CLI step — the tools act
    /// on profiles `terabox auth login` already registered.
    Serve,
}

#[derive(Subcommand)]
enum ShareAction {
    /// Save a share link's files directly into your drive without downloading locally.
    Save {
        /// Share link, `?surl=` form, or bare code. Any mirror domain works.
        link: String,
        /// Drive folder to save into. Defaults to the active profile's `save_to`, then `/terabox-rs`.
        #[arg(long, value_name = "PATH")]
        to: Option<String>,
        /// Password for a protected share link (4 letters/digits). Overrides `?pwd=`.
        #[arg(long, value_name = "CODE", value_parser = parse_share_pwd)]
        password: Option<String>,
        /// Do not answer the server's anti-bot drag challenge when a save demands one.
        #[arg(long)]
        no_solve_captcha: bool,
    },
    /// List share links created by the active account.
    List {
        /// Maximum shares to return.
        #[arg(long, default_value_t = 200)]
        limit: u32,
        /// Show only currently active links.
        #[arg(long)]
        active: bool,
    },
    /// Cancel/revoke created share links by ID.
    Cancel {
        /// Share IDs from `terabox share list`.
        #[arg(required = true, num_args = 1.., value_name = "SHARE_ID")]
        share_ids: Vec<u64>,
        /// Cancel without prompting. Obligatory when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum TrashAction {
    /// List items in the recycle bin.
    List {
        /// Maximum items to return.
        #[arg(long, default_value_t = 200)]
        limit: u32,
    },
    /// Restore items from the recycle bin by FS_ID.
    Restore {
        /// Item FS_IDs from `terabox trash list`.
        #[arg(required = true, num_args = 1.., value_name = "FS_ID")]
        fs_ids: Vec<u64>,
    },
    /// Permanently delete items from the recycle bin by FS_ID.
    Delete {
        /// Item FS_IDs from `terabox trash list`.
        #[arg(required = true, num_args = 1.., value_name = "FS_ID")]
        fs_ids: Vec<u64>,
        /// Delete permanently without prompting. Obligatory when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
    },
    /// Empty the entire recycle bin permanently.
    Clear {
        /// Empty the recycle bin without prompting. Obligatory when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum TransfersAction {
    /// List every partial left in the state dir, newest activity first.
    List,
    /// Delete partials whose last byte is older than AGE (`7d`, `12h`, `90m`, `45s`). Every row is
    /// named before anything is removed, and a partial with no readable date is never touched.
    Clean {
        #[arg(long, value_name = "AGE", value_parser = parse_age)]
        older_than: std::time::Duration,
        /// Also remove a partial that is merely complete, and so could have been finished for free.
        #[arg(long)]
        force: bool,
    },
}

/// A prune age. `0` is rejected rather than honoured: "older than nothing" would include the transfer
/// running right this second, which is the one thing this command must never eat.
fn parse_age(text: &str) -> std::result::Result<std::time::Duration, String> {
    let (number, seconds_per_unit) = match (text.strip_suffix('d'), text.strip_suffix('h')) {
        (Some(n), _) => (n, 86_400),
        (_, Some(n)) => (n, 3_600),
        _ => match (text.strip_suffix('m'), text.strip_suffix('s')) {
            (Some(n), _) => (n, 60),
            (_, Some(n)) => (n, 1),
            _ => (text, 1),
        },
    };
    let value: u64 = number
        .trim()
        .parse()
        .map_err(|_| format!("{text} is not an age like 7d, 12h, 90m or 45s"))?;
    if value == 0 {
        return Err("0 would also prune a transfer that is running now".to_string());
    }
    Ok(std::time::Duration::from_secs(
        value.saturating_mul(seconds_per_unit),
    ))
}

/// The service's own rule for a share access code: exactly four letters or digits. Enforced at
/// the parser so a wrong-shaped code is refused before a session is even loaded — and again in
/// core, so every face holds the same rule.
fn parse_share_pwd(text: &str) -> std::result::Result<String, String> {
    if text.chars().count() == 4 && text.chars().all(|c| c.is_ascii_alphanumeric()) {
        Ok(text.to_string())
    } else {
        Err("the access code must be exactly 4 letters or digits".to_string())
    }
}

/// Write this binary's own completion script. clap generates it from the live command tree, so
/// the script and the parser share one source of truth: a new flag is completed the moment it
/// exists, with no second file to forget.
fn print_completions(shell: clap_complete::Shell) {
    use clap::CommandFactory;
    clap_complete::generate(
        shell,
        &mut Cli::command(),
        "terabox",
        &mut std::io::stdout(),
    );
}

#[derive(Subcommand)]
enum CacheAction {
    /// Drop cached listings: every account's, or one profile's share of them. The report counts what
    /// it dropped by account — the drive paths are the private part and are never printed.
    Clear {
        /// Profile whose listings to drop. Omitted: the whole store.
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuthAction {
    /// Log in with credentials, answering a challenge if the server asks for one. The profile is
    /// `--as NAME`, else derived from the address; a new or re-logged-in account becomes the active
    /// one, so the next command runs as the account you just signed in.
    Login {
        /// Read the password from stdin instead of prompting.
        #[arg(long)]
        password_stdin: bool,
        /// Finish a challenge an earlier invocation left behind.
        #[arg(long)]
        code: Option<String>,
        /// Keep the password so an expired session can refresh itself.
        #[arg(long)]
        save_password: bool,
        /// Name the profile to sign into, instead of deriving one from the address.
        #[arg(long = "as", value_name = "NAME")]
        profile: Option<String>,
        /// Sign into a name that already holds a different account, replacing that account's session.
        #[arg(long)]
        force: bool,
    },
    /// Identity, tier, quota, and session validity. `--all` asks every registered profile in turn.
    Status {
        /// Report on all accounts, each with its own answer, so one dead session cannot hide the rest.
        #[arg(long)]
        all: bool,
    },
    /// Every registered profile: name, account, where its secrets live, how old the session is, and
    /// which one commands act as. Reads the registry and the store only — no server calls.
    List,
    /// Make a registered profile the active one. `use` is accepted as an alias.
    #[command(alias = "use")]
    Switch { name: String },
    /// Forget an account and delete its session and stored password. No name means the active
    /// profile; `--all` means every one. Logging out of the active profile leaves no account active:
    /// the next command has to be pointed at one.
    Logout {
        name: Option<String>,
        /// Log out of every registered profile.
        #[arg(long)]
        all: bool,
    },
    /// Report a challenge an earlier invocation left behind.
    Pending,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let out = render::Out { json: cli.json };
    let result = run(&cli, &out).await;
    match result {
        Ok(Ran::Clean) => ExitCode::SUCCESS,
        // A pull that lost files exits non-zero while its envelope still says `ok:true`: the
        // operation completed and explained itself, but `0` has to mean every byte asked for landed.
        Ok(Ran::Partial) => ExitCode::from(render::PARTIAL),
        Err(error) => {
            out.error(&error);
            ExitCode::from(render::exit_code(&error))
        }
    }
}

/// How a command finished, kept apart from `Result` because "completed, some files did not" is
/// neither an error nor a clean success, and a script has to tell the three apart without reading
/// prose.
enum Ran {
    Clean,
    Partial,
}

/// The Ctrl+C watcher for one transfer run: the first signal asks the run to stop — a cooperative
/// cancel that keeps every byte already on disk resumable — and the second kills the process
/// outright with the SIGINT code, for a run that cannot stop promptly. The caller aborts it when
/// the op finishes, so it never eats a later command's signals.
fn cancel_watcher(cancel: &CancellationToken) -> tokio::task::JoinHandle<()> {
    let cancel = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_err() {
            return;
        }
        cancel.cancel();
        if tokio::signal::ctrl_c().await.is_ok() {
            std::process::exit(i32::from(render::CANCELLED));
        }
    })
}

async fn run(cli: &Cli, out: &render::Out) -> Result<Ran> {
    // Completions come from the parser itself and must work on a bare machine — no config dir,
    // no keyring, no network — so they are answered before anything is resolved.
    if let Command::Completions { shell } = &cli.command {
        print_completions(*shell);
        return Ok(Ran::Clean);
    }
    let paths = Paths::resolve()?;
    paths.create_all()?;
    let ops = Ops::new(paths.clone(), cli.wire_dump.as_deref()).await?;
    match &cli.command {
        Command::Auth { action } => auth(&ops, out, action, cli.account.as_deref())
            .await
            .map(|_| Ran::Clean),
        Command::Ls { path, limit, live } => {
            // The cache's answer first, the drive's second, the difference last: three facts about
            // two sources, printed in the order they arrived and never merged into one list.
            let read = ops
                .read_listing(cli.account.as_deref(), path, *limit, *live)
                .await?;
            out.emit(&read, || listing_text(&read));
            // Every shape this command can finish in is a `0`: the drive answered, or the cache
            // answered and said so with its age and the refusal beside it. A refusal that left
            // nothing to show is the error, and it exits `10` the way it always did.
            Ok(Ran::Clean)
        }
        Command::Cache { action } => match action {
            CacheAction::Clear { name } => {
                // The profile name is resolved by core through the same selector every account
                // command uses: a typo here is the same `NoSuchAccount` (exit 2) it is for
                // `--account`, not a clear that quietly dropped nothing.
                let cleared = ops.cache_clear(name.as_deref())?;
                out.emit(&cleared, || clear_text(&cleared));
                Ok(Ran::Clean)
            }
        },
        Command::Search {
            key,
            dir,
            no_recursion,
            folders_only,
            limit,
            live,
        } => {
            // A throttled walk spends real seconds waiting; on a terminal those seconds have to
            // say what they are for, and on the machine face the waits arrive as their own event
            // lines before the envelope (the same framing `get` uses).
            let progress = progress::reporter(out.json);
            let ask = terabox_core::ops::SearchQuery {
                key: key.clone(),
                dir: dir.clone(),
                recursive: !no_recursion,
                folders_only: *folders_only,
                limit: *limit,
            };
            let read = ops
                .read_search(cli.account.as_deref(), &ask, *live, &progress)
                .await?;
            out.emit(&read, || {
                search_read_text(&ask.key, &ask.dir, ask.recursive, ask.folders_only, &read)
            });
            // A walk the server stopped short of an answer is the class `9` already names: the
            // command finished and said what is missing, and `0` has to keep meaning "the whole
            // answer arrived". A refusal that answered nothing at all reaches here only when the
            // cache had rows to show, and then the command *did* answer — with its age, its
            // coverage and the refusal named — so the number is `0`. A refusal with nothing in hand
            // and nothing stored never reaches here: it is the error, and it exits `10`.
            Ok(ran_for(&read.report, &read.cache))
        }
        Command::Get {
            sources,
            to,
            force,
            recursive,
            allow_root,
            depth,
            concurrency,
            pre_count,
            spans,
            save_to,
            keep_copy,
            no_solve_captcha,
            password,
            dry_run,
        } => {
            let resolved_concurrency = if *dry_run {
                concurrency
                    .map(|n| n.max(1))
                    .unwrap_or(terabox_core::ops::DEFAULT_CONCURRENCY)
            } else {
                match concurrency {
                    Some(n) => (*n).max(1),
                    None => ops.default_concurrency(cli.account.as_deref()).await,
                }
            };
            // One token per run, and a watcher scoped to it: Ctrl+C asks this run to stop
            // cooperatively — bytes kept resumable, the run naming itself `Cancelled` — instead
            // of killing the process silent.
            let cancel = CancellationToken::new();
            let watcher = cancel_watcher(&cancel);
            let fetch = terabox_core::ops::Fetch {
                to: to.clone(),
                force: *force,
                recursive: *recursive,
                allow_root: *allow_root,
                // Bound by an explicit field rather than `..Default::default()`, so adding an option
                // to `Fetch` fails the build here instead of silently defaulting in a new behaviour.
                depth: *depth,
                concurrency: resolved_concurrency,
                pre_count: *pre_count,
                spans: *spans,
                save_to: save_to.clone(),
                keep_copy: *keep_copy,
                solve_captcha: !*no_solve_captcha,
                invoker_handover: false,
            };
            if sources.len() == 1 {
                let source = &sources[0];
                if *dry_run {
                    let result = ops
                        .plan_get(
                            cli.account.as_deref(),
                            source,
                            password.as_deref(),
                            &fetch,
                            &cancel,
                        )
                        .await;
                    watcher.abort();
                    let report = result?;
                    out.emit(&report, || dry_run_text(&report));
                    return Ok(if report.complete() {
                        Ran::Clean
                    } else {
                        Ran::Partial
                    });
                }
                if source.starts_with("http://") || source.starts_with("https://") {
                    // A share link is not a drive path and must not be treated as one: this route runs
                    // through ops.get_share, which stages the file in the drive first (the doc there
                    // says why the direct share endpoints cannot be reached from a passport session).
                    // Every other part of the pull is the same machinery the drive path uses.
                    let progress = progress::reporter(out.json);
                    let started = std::time::Instant::now();
                    let result = ops
                        .get_share_with_password(
                            cli.account.as_deref(),
                            source,
                            password.as_deref(),
                            &fetch,
                            &progress,
                            &cancel,
                        )
                        .await;
                    // Aborted before the `?`: the watcher must not outlive the run even when the run
                    // ended in an error, or it would eat a later command's signals.
                    watcher.abort();
                    let report = result?;
                    let elapsed = started.elapsed();
                    out.emit(&report, || report_text(&report, elapsed));
                    return Ok(if report.complete() {
                        Ran::Clean
                    } else {
                        Ran::Partial
                    });
                }
                // Bars on a terminal that owns stderr, plain lines when piped, one JSON object per line
                // under `--json`. The face picks the rendering; what happened, and what the run's rate
                // means against it, is core's to say once.
                let progress = progress::reporter(out.json);
                let started = std::time::Instant::now();
                let result = ops
                    .get_with_progress(cli.account.as_deref(), source, &fetch, &progress, &cancel)
                    .await;
                watcher.abort();
                let report = result?;
                let elapsed = started.elapsed();
                out.emit(&report, || report_text(&report, elapsed));
                return Ok(if report.complete() {
                    Ran::Clean
                } else {
                    Ran::Partial
                });
            }

            if *dry_run {
                let mut entries = Vec::with_capacity(sources.len());
                for source in sources {
                    if cancel.is_cancelled() {
                        break;
                    }
                    match ops
                        .plan_get(
                            cli.account.as_deref(),
                            source,
                            password.as_deref(),
                            &fetch,
                            &cancel,
                        )
                        .await
                    {
                        Ok(report) => entries.push(BatchDryRunEntry {
                            source: source.clone(),
                            report: Some(report),
                            error: None,
                        }),
                        Err(err) => entries.push(BatchDryRunEntry {
                            source: source.clone(),
                            report: None,
                            error: Some(err.to_string()),
                        }),
                    }
                }
                watcher.abort();
                let batch = BatchDryRunReport::new(sources.len(), entries, cancel.is_cancelled());
                out.emit(&batch, || batch_dry_run_text(&batch));
                return Ok(if batch.complete() {
                    Ran::Clean
                } else {
                    Ran::Partial
                });
            }

            let total_started = std::time::Instant::now();
            let mut entries = Vec::with_capacity(sources.len());
            for (idx, source) in sources.iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                if !out.json {
                    eprintln!("[{}/{}] {}", idx + 1, sources.len(), source);
                }
                let progress = progress::reporter(out.json);
                let started = std::time::Instant::now();
                let result = if source.starts_with("http://") || source.starts_with("https://") {
                    ops.get_share_with_password(
                        cli.account.as_deref(),
                        source,
                        password.as_deref(),
                        &fetch,
                        &progress,
                        &cancel,
                    )
                    .await
                } else {
                    ops.get_with_progress(
                        cli.account.as_deref(),
                        source,
                        &fetch,
                        &progress,
                        &cancel,
                    )
                    .await
                };
                let elapsed = started.elapsed();
                match result {
                    Ok(report) => entries.push(BatchGetEntry {
                        source: source.clone(),
                        elapsed_ms: elapsed.as_millis() as u64,
                        report: Some(report),
                        error: None,
                    }),
                    Err(err) => entries.push(BatchGetEntry {
                        source: source.clone(),
                        elapsed_ms: elapsed.as_millis() as u64,
                        report: None,
                        error: Some(err.to_string()),
                    }),
                }
            }
            watcher.abort();
            let total_elapsed = total_started.elapsed();
            let batch = BatchGetReport::new(sources.len(), entries, cancel.is_cancelled());
            out.emit(&batch, || batch_report_text(&batch, total_elapsed));
            Ok(if batch.complete() {
                Ran::Clean
            } else {
                Ran::Partial
            })
        }
        Command::Put {
            sources,
            to,
            force,
            recursive,
            concurrency,
            dry_run,
        } => {
            let resolved_concurrency = if *dry_run {
                concurrency
                    .map(|n| n.max(1))
                    .unwrap_or(terabox_core::ops::DEFAULT_CONCURRENCY)
            } else {
                match concurrency {
                    Some(n) => (*n).max(1),
                    None => ops.default_concurrency(cli.account.as_deref()).await,
                }
            };
            let put = terabox_core::ops::Put {
                to: to.clone(),
                force: *force,
                recursive: *recursive,
                // Bound by an explicit field rather than `..Default::default()`, so adding an option
                // to `Put` fails the build here instead of silently defaulting in a new behaviour.
                concurrency: resolved_concurrency,
            };
            // One token per run, watcher scoped to it — the same Ctrl+C contract `get` keeps.
            let cancel = CancellationToken::new();
            let watcher = cancel_watcher(&cancel);
            if *dry_run {
                let result = ops
                    .plan_put(cli.account.as_deref(), sources, &put, &cancel)
                    .await;
                watcher.abort();
                let report = result?;
                out.emit(&report, || dry_run_text(&report));
                return Ok(if report.complete() {
                    Ran::Clean
                } else {
                    Ran::Partial
                });
            }
            let progress = progress::reporter(out.json);
            let started = std::time::Instant::now();
            let result = ops
                .put_with_progress(cli.account.as_deref(), sources, &put, &progress, &cancel)
                .await;
            watcher.abort();
            let report = result?;
            let elapsed = started.elapsed();
            out.emit(&report, || put_text(&report, elapsed));
            Ok(if report.complete() {
                Ran::Clean
            } else {
                Ran::Partial
            })
        }
        Command::Transfers { action } => {
            transfers(&ops, out, action).await?;
            Ok(Ran::Clean)
        }
        Command::Del { paths, yes } => del(&ops, out, cli.account.as_deref(), paths, *yes).await,
        Command::Mkdir { path } => {
            let report = ops.mkdir(cli.account.as_deref(), path).await?;
            out.emit(&report, || mkdir_text(&report));
            Ok(Ran::Clean)
        }
        Command::Rename { path, newname } => {
            let report = ops.rename(cli.account.as_deref(), path, newname).await?;
            out.emit(&report, || rename_text(&report));
            Ok(Ran::Clean)
        }
        Command::Mv { args } => {
            let (dest, sources) = args.split_last().expect("clap num_args = 2..");
            let report = ops.r#move(cli.account.as_deref(), sources, dest).await?;
            out.emit(&report, || move_text(&report));
            Ok(Ran::Clean)
        }
        Command::Cp { args } => {
            let (dest, sources) = args.split_last().expect("clap num_args = 2..");
            let report = ops.copy(cli.account.as_deref(), sources, dest).await?;
            out.emit(&report, || copy_text(&report));
            Ok(Ran::Clean)
        }
        Command::Share {
            action:
                Some(ShareAction::Save {
                    link,
                    to,
                    password,
                    no_solve_captcha,
                }),
            ..
        }
        | Command::Save {
            link,
            to,
            password,
            no_solve_captcha,
        } => {
            save_share(
                &ops,
                out,
                cli.account.as_deref(),
                link,
                password.as_deref(),
                to.as_deref(),
                !*no_solve_captcha,
            )
            .await
        }
        Command::Share {
            action: Some(ShareAction::List { limit, active }),
            ..
        } => {
            let mut report = ops.share_list(cli.account.as_deref(), *limit).await?;
            if *active {
                report.shares.retain(|s| s.active);
            }
            out.emit(&report, || share_list_text(&report, *active));
            Ok(Ran::Clean)
        }
        Command::Share {
            action: Some(ShareAction::Cancel { share_ids, yes }),
            ..
        } => {
            share_cancel(&ops, out, cli.account.as_deref(), share_ids, *yes).await?;
            Ok(Ran::Clean)
        }
        Command::Share {
            action: None,
            paths,
            period,
            password,
        } => {
            let create = terabox_core::ops::ShareCreate {
                period: *period,
                // Bound by an explicit field rather than `..Default::default()`, so adding an
                // option to `ShareCreate` fails the build here instead of silently defaulting
                // in a new behaviour.
                password: password.clone(),
            };
            let created = ops
                .share_create(cli.account.as_deref(), paths, &create)
                .await?;
            out.emit(&created, || share_created_text(&created));
            Ok(Ran::Clean)
        }
        Command::Trash { action } => {
            trash(&ops, out, cli.account.as_deref(), action).await?;
            Ok(Ran::Clean)
        }
        Command::Du { path } => {
            let cancel = CancellationToken::new();
            let watcher = cancel_watcher(&cancel);
            let result = ops
                .count_folder(cli.account.as_deref(), path, &cancel)
                .await;
            watcher.abort();
            let report = result?;
            out.emit(&report, || du_text(&report));
            Ok(if report.failures.is_empty() {
                Ran::Clean
            } else {
                Ran::Partial
            })
        }
        Command::Dupes {
            path,
            recursive,
            delete,
            noprompt,
        } => {
            dupes(
                &ops,
                out,
                cli.account.as_deref(),
                path,
                *recursive,
                *delete,
                *noprompt,
            )
            .await
        }
        Command::Link {
            link,
            per_dir,
            depth,
            max_requests,
            password,
            full,
        } => {
            let (per_dir, depth, max_requests) = if *full {
                (200, 64, 500)
            } else {
                (*per_dir, *depth, *max_requests)
            };
            let info = ops
                .share_ls_with_password(link, password.as_deref(), per_dir, depth, max_requests)
                .await?;
            out.emit(&info, || share_text(&info));
            Ok(Ran::Clean)
        }
        Command::Completions { .. } => {
            // Answered at the top of `run`, before any config is touched; nothing reaches here.
            Ok(Ran::Clean)
        }
        Command::Mcp { action } => match action {
            McpAction::Serve => {
                mcp::serve(cli.wire_dump.as_deref()).await?;
                Ok(Ran::Clean)
            }
        },
    }
}

/// The delete's confirmation gate, kept in the face: *whether to ask* is presentation, what the
/// delete does is core's. A terminal run sees every path it is about to lose and answers; a run
/// with no terminal to ask on needs `--yes`, so a piped or cron'd command can never delete by
/// accident — and is never left waiting on a prompt nobody can answer.
async fn del(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    paths: &[String],
    yes: bool,
) -> Result<Ran> {
    // The core's own guard, run before the prompt: a confirmation whose answer would be refused
    // anyway ("delete / ? y" → "error: / is the whole drive") teaches the user that the prompt
    // lies. One source of truth — the face asks *whether* to delete, core decides *what may be*
    // deleted.
    if let Some(refusal) = terabox_core::ops::delete_guard(paths) {
        return Err(refusal);
    }
    if !yes {
        if !prompt::has_tty() {
            return Err(TeraBoxError::ConfirmationRequired);
        }
        eprintln!(
            "about to delete {} drive path{} (a folder takes everything beneath it):",
            paths.len(),
            if paths.len() == 1 { "" } else { "s" }
        );
        for path in paths {
            eprintln!("  {path}");
        }
        let answer = prompt::line(if paths.len() == 1 {
            "delete it? [y/N] "
        } else {
            "delete these? [y/N] "
        })?;
        if !matches!(answer.as_str(), "y" | "Y" | "yes" | "Yes" | "YES") {
            if out.json {
                return Err(terabox_core::error::TeraBoxError::Cancelled);
            }
            println!("cancelled: nothing deleted");
            return Ok(Ran::Clean);
        }
    }
    let report = ops.delete(account, paths).await?;
    out.emit(&report, || delete_text(&report));
    Ok(if report.complete() {
        Ran::Clean
    } else {
        Ran::Partial
    })
}

/// A delete's report in words: one `-` row per path the drive took, refusals named with their
/// reason, and a tally to check against what was asked for.
fn delete_text(report: &DeleteReport) -> String {
    let mut lines: Vec<String> = report
        .deleted
        .iter()
        .map(|path| format!("- {path}"))
        .collect();
    for failure in &report.failures {
        lines.push(format!("{}: {}", failure.path, failure.reason));
    }
    let tally = if report.failures.is_empty() {
        format!(
            "deleted {} path{}",
            report.deleted.len(),
            if report.deleted.len() == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "deleted {}, {} failed",
            report.deleted.len(),
            report.failures.len()
        )
    };
    lines.push(render::dim(&tally));
    lines.join("\n")
}

/// A created share as the user sees it: the link first because it is the thing to copy, then the
/// two facts that change how the link is used — the code to send alongside it, and when it dies.
fn share_created_text(created: &CreatedShare) -> String {
    let mut lines = vec![created.link.clone()];
    if let Some(pwd) = &created.password {
        lines.push(format!("access code: {pwd}"));
    }
    lines.push(match created.expires_at {
        Some(at) => format!("expires: {}", render::date(at)),
        None => "expires: never".to_string(),
    });
    lines.join("\n")
}

fn confirm_action(
    out: &render::Out,
    yes: bool,
    header: &str,
    items: &[String],
    question: &str,
    cancel_msg: &str,
) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !prompt::has_tty() {
        return Err(TeraBoxError::ConfirmationRequired);
    }
    eprintln!("{header}");
    for item in items {
        eprintln!("  {item}");
    }
    let answer = prompt::line(question)?;
    if matches!(answer.as_str(), "y" | "Y" | "yes" | "Yes" | "YES") {
        Ok(true)
    } else if out.json {
        Err(TeraBoxError::Cancelled)
    } else {
        println!("{cancel_msg}");
        Ok(false)
    }
}

async fn share_cancel(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    share_ids: &[u64],
    yes: bool,
) -> Result<()> {
    if let Some(refusal) = terabox_core::ops::share_ids_guard(share_ids) {
        return Err(refusal);
    }
    let items: Vec<String> = share_ids.iter().map(u64::to_string).collect();
    if !confirm_action(
        out,
        yes,
        &format!(
            "about to cancel {} share link{}:",
            share_ids.len(),
            if share_ids.len() == 1 { "" } else { "s" }
        ),
        &items,
        if share_ids.len() == 1 {
            "cancel this share link? [y/N] "
        } else {
            "cancel these share links? [y/N] "
        },
        "cancelled: no share links changed",
    )? {
        return Ok(());
    }
    let report = ops.share_cancel(account, share_ids).await?;
    out.emit(&report, || share_cancel_text(&report));
    Ok(())
}

async fn trash(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    action: &TrashAction,
) -> Result<()> {
    match action {
        TrashAction::List { limit } => {
            let entries = ops.trash_list(account, *limit).await?;
            out.emit(&entries, || trash_list_text(&entries));
            Ok(())
        }
        TrashAction::Restore { fs_ids } => {
            let report = ops.trash_restore(account, fs_ids).await?;
            out.emit(&report, || trash_restore_text(&report));
            Ok(())
        }
        TrashAction::Delete { fs_ids, yes } => {
            if let Some(refusal) = terabox_core::ops::trash_ids_guard(fs_ids) {
                return Err(refusal);
            }
            let items: Vec<String> = fs_ids.iter().map(u64::to_string).collect();
            if !confirm_action(
                out,
                *yes,
                &format!(
                    "about to permanently delete {} recycle bin item{}:",
                    fs_ids.len(),
                    if fs_ids.len() == 1 { "" } else { "s" }
                ),
                &items,
                if fs_ids.len() == 1 {
                    "permanently delete it? [y/N] "
                } else {
                    "permanently delete these? [y/N] "
                },
                "cancelled: nothing deleted from recycle bin",
            )? {
                return Ok(());
            }
            let report = ops.trash_delete(account, fs_ids).await?;
            out.emit(&report, || trash_delete_text(&report));
            Ok(())
        }
        TrashAction::Clear { yes } => {
            if !confirm_action(
                out,
                *yes,
                "about to empty the entire recycle bin permanently (cannot be undone).",
                &[],
                "empty recycle bin? [y/N] ",
                "cancelled: recycle bin unchanged",
            )? {
                return Ok(());
            }
            let report = ops.trash_clear(account).await?;
            out.emit(&report, || trash_clear_text(&report));
            Ok(())
        }
    }
}

fn trash_list_text(entries: &[TrashEntry]) -> String {
    if entries.is_empty() {
        return "recycle bin is empty".to_string();
    }
    let mut lines = Vec::with_capacity(entries.len() + 1);
    for e in entries {
        let size_cell = if e.is_dir {
            "d".to_string()
        } else {
            render::human_bytes(e.size)
        };
        let date_cell = e.deleted_at.map_or_else(|| "-".to_string(), render::date);
        let left_note = e
            .left_days
            .map(|d| format!("  {d}d left"))
            .unwrap_or_default();
        let display_path = if !e.path.is_empty() {
            if e.is_dir && !e.path.ends_with('/') {
                format!("{}/", e.path)
            } else {
                e.path.clone()
            }
        } else if e.is_dir {
            format!("{}/", e.name)
        } else {
            e.name.clone()
        };
        lines.push(format!(
            "{}  {}  {}  {}{}",
            render::dim(&render::right(&e.fs_id.to_string(), 16)),
            render::dim(&render::right(&size_cell, 10)),
            render::dim(&render::right(&date_cell, 16)),
            display_path,
            render::dim(&left_note),
        ));
    }
    lines.push(render::dim(&format!(
        "{} item(s) in recycle bin",
        entries.len()
    )));
    lines.join("\n")
}

fn trash_restore_text(report: &TrashRestoreReport) -> String {
    let mut lines: Vec<String> = report.restored.iter().map(|id| format!("+ {id}")).collect();
    let task = report
        .task_id
        .map(|t| format!(" (task {t})"))
        .unwrap_or_default();
    lines.push(render::dim(&format!(
        "restored {} item(s){task}",
        report.restored.len()
    )));
    lines.join("\n")
}

fn trash_delete_text(report: &TrashDeleteReport) -> String {
    let mut lines: Vec<String> = report.deleted.iter().map(|id| format!("- {id}")).collect();
    let task = report
        .task_id
        .map(|t| format!(" (task {t})"))
        .unwrap_or_default();
    lines.push(render::dim(&format!(
        "permanently deleted {} item(s){task}",
        report.deleted.len()
    )));
    lines.join("\n")
}

fn trash_clear_text(report: &TrashClearReport) -> String {
    match report.task_id {
        Some(id) => format!("recycle bin cleared (task {id})"),
        None => "recycle bin cleared".to_string(),
    }
}

fn share_list_text(report: &ShareListReport, active_only: bool) -> String {
    if report.shares.is_empty() {
        return if active_only {
            "no active share links".to_string()
        } else {
            "no share links".to_string()
        };
    }
    let mut lines = Vec::with_capacity(report.shares.len() * 2 + 1);
    for s in &report.shares {
        let status = if s.active { "active" } else { "inactive" };
        let pwd_note = s
            .password
            .as_deref()
            .map(|p| format!("  pwd: {p}"))
            .unwrap_or_default();
        let expiry = if s.expired_days == 0 {
            "expires: never".to_string()
        } else if let Some(at) = s.expires_at {
            format!("expires: {} ({}d)", render::date(at), s.expired_days)
        } else {
            format!("expires: {}d", s.expired_days)
        };
        let created = s
            .created_at
            .map(|t| format!("  created: {}", render::date(t)))
            .unwrap_or_default();
        lines.push(format!(
            "[{}] {}  {}  {} file(s) ({})",
            s.share_id,
            status,
            s.name,
            s.file_count,
            render::human_bytes(s.size)
        ));
        lines.push(format!(
            "  {}{}{}",
            s.link,
            pwd_note,
            render::dim(&format!("  {expiry}{created}"))
        ));
    }
    lines.push(render::dim(&format!(
        "showing {} of {} share(s)",
        report.shares.len(),
        report.total
    )));
    lines.join("\n")
}

fn share_cancel_text(report: &ShareCancelReport) -> String {
    let mut lines: Vec<String> = report
        .cancelled
        .iter()
        .map(|id| format!("- {id}"))
        .collect();
    lines.push(render::dim(&format!(
        "cancelled {} share(s)",
        report.cancelled.len()
    )));
    lines.join("\n")
}

async fn save_share(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    link: &str,
    password: Option<&str>,
    to: Option<&str>,
    solve_captcha: bool,
) -> Result<Ran> {
    let cancel = CancellationToken::new();
    let watcher = cancel_watcher(&cancel);
    let progress = progress::reporter(out.json);
    let result = ops
        .share_save_to_drive(
            account,
            link,
            password,
            to,
            solve_captcha,
            &progress,
            &cancel,
        )
        .await;
    watcher.abort();
    let report = result?;
    out.emit(&report, || share_saved_text(&report));
    Ok(Ran::Clean)
}

fn share_saved_text(report: &ShareSaveReport) -> String {
    let mut lines = vec![format!(
        "saved {} file(s) ({} skipped, {} subfolder(s)) to {}",
        report.saved, report.skipped, report.folders, report.to
    )];
    for path in &report.paths {
        lines.push(format!("+ {path}"));
    }
    lines.join("\n")
}

fn du_text(report: &FolderCount) -> String {
    let mut lines = vec![format!(
        "{} ({} B) across {} file(s), {} folder(s) in {}",
        render::human_bytes(report.bytes),
        report.bytes,
        report.files,
        report.folders,
        report.path
    )];
    for failure in &report.failures {
        lines.push(format!("{}: {}", failure.path, failure.reason));
    }
    lines.join("\n")
}

#[derive(Debug, PartialEq, Eq)]
enum PreserveChoice {
    Keep(std::collections::HashSet<usize>),
    Quit,
}

/// Parse an `fdupes -d` preservation specification for a group of `len` files:
/// empty preserves `1`, `all`/`a` preserves every copy, `quit`/`q` cancels, and numbers/ranges
/// (e.g. `1, 3` or `1-2`) preserve the chosen 1-based copies.
fn parse_preserve_spec(input: &str, len: usize) -> std::result::Result<PreserveChoice, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(PreserveChoice::Keep(std::collections::HashSet::from([1])));
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "all" | "a") {
        return Ok(PreserveChoice::Keep((1..=len).collect()));
    }
    if matches!(lower.as_str(), "quit" | "q") {
        return Ok(PreserveChoice::Quit);
    }
    let mut keep = std::collections::HashSet::new();
    for tok in trimmed
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
    {
        if let Some((a, b)) = tok.split_once('-') {
            let start = a
                .parse::<usize>()
                .map_err(|_| format!("invalid number in range: {tok}"))?;
            let end = b
                .parse::<usize>()
                .map_err(|_| format!("invalid number in range: {tok}"))?;
            if start < 1 || end > len || start > end {
                return Err(format!("range out of bounds (expected 1..={len}): {tok}"));
            }
            keep.extend(start..=end);
        } else {
            let idx = tok
                .parse::<usize>()
                .map_err(|_| format!("invalid selection: {tok}"))?;
            if idx < 1 || idx > len {
                return Err(format!("index out of bounds (expected 1..={len}): {idx}"));
            }
            keep.insert(idx);
        }
    }
    if keep.is_empty() {
        return Err(format!(
            "enter numbers 1-{len} (comma/space separated), ranges like 1-2, 'all', or 'quit'"
        ));
    }
    Ok(PreserveChoice::Keep(keep))
}

async fn dupes(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    path: &str,
    recursive: bool,
    delete: bool,
    noprompt: bool,
) -> Result<Ran> {
    let cancel = CancellationToken::new();
    let watcher = cancel_watcher(&cancel);
    let scan_res = ops.scan_dupes(account, path, recursive, &cancel).await;
    watcher.abort();
    let mut report = scan_res?;

    if !delete || report.groups.is_empty() {
        out.emit(&report, || dupes_text(&report));
        return Ok(if report.failures.is_empty() {
            Ran::Clean
        } else {
            Ran::Partial
        });
    }

    let mut to_delete = Vec::new();
    if noprompt {
        for group in &report.groups {
            for entry in group.files.iter().skip(1) {
                to_delete.push(entry.path.clone());
            }
        }
    } else {
        if !prompt::has_tty() {
            return Err(TeraBoxError::ConfirmationRequired);
        }
        let total = report.groups.len();
        for (idx, group) in report.groups.iter().enumerate() {
            eprintln!(
                "Set {} of {} ({} each, {} copies):",
                idx + 1,
                total,
                render::human_bytes(group.size),
                group.files.len()
            );
            for (fi, entry) in group.files.iter().enumerate() {
                eprintln!("  [{}] {}", fi + 1, entry.path);
            }
            loop {
                let answer = prompt::line(&format!(
                    "preserve files [1 - {}, all, quit] (default: 1): ",
                    group.files.len()
                ))?;
                match parse_preserve_spec(&answer, group.files.len()) {
                    Ok(PreserveChoice::Keep(keep)) => {
                        for (fi, entry) in group.files.iter().enumerate() {
                            if !keep.contains(&(fi + 1)) {
                                to_delete.push(entry.path.clone());
                            }
                        }
                        break;
                    }
                    Ok(PreserveChoice::Quit) => {
                        if out.json {
                            return Err(TeraBoxError::Cancelled);
                        }
                        println!("cancelled: nothing deleted");
                        return Ok(Ran::Clean);
                    }
                    Err(err) => {
                        eprintln!("{err}");
                    }
                }
            }
        }
    }

    let delete_partial = if !to_delete.is_empty() {
        let del = ops.delete(account, &to_delete).await?;
        let partial = !del.complete();
        report.deleted = Some(del);
        partial
    } else {
        false
    };

    out.emit(&report, || dupes_text(&report));
    Ok(if !report.failures.is_empty() || delete_partial {
        Ran::Partial
    } else {
        Ran::Clean
    })
}

fn dupes_text(report: &DupesReport) -> String {
    let mut lines = Vec::new();
    if report.groups.is_empty() {
        lines.push(format!("no duplicate files found in {}", report.path));
    } else {
        for (i, group) in report.groups.iter().enumerate() {
            lines.push(format!(
                "Set {} ({} each, {} copies):",
                i + 1,
                render::human_bytes(group.size),
                group.files.len()
            ));
            for entry in &group.files {
                lines.push(format!("  {}", entry.path));
            }
        }
        lines.push(render::dim(&format!(
            "{} duplicate group(s), {} extra file(s), {} reclaimable",
            report.groups.len(),
            report.duplicate_files,
            render::human_bytes(report.wasted_bytes)
        )));
    }
    for failure in &report.failures {
        lines.push(format!("{}: {}", failure.path, failure.reason));
    }
    if let Some(del) = &report.deleted {
        lines.push(delete_text(del));
    }
    lines.join("\n")
}

/// A created folder in words: the path the drive accepted, which is where a following `put --to`
/// or `mv` can point.
fn mkdir_text(report: &MkdirReport) -> String {
    format!("created {}", report.created)
}

/// A rename in words: both paths, because the old name is what the user typed and the new one is
/// what every later command has to type instead.
fn rename_text(report: &RenameReport) -> String {
    format!("renamed {} → {}", report.from, report.to)
}

/// A move in words: one line per accepted item, matching `copy_text`.
fn move_text(report: &MoveReport) -> String {
    report
        .moved
        .iter()
        .map(|item| format!("moved {} → {}", item.from, item.to))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A copy in words: one line per accepted item, matching `move_text`.
fn copy_text(report: &CopyReport) -> String {
    report
        .copied
        .iter()
        .map(|item| format!("copied {} → {}", item.from, item.to))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Which exit class a search answer belongs to: a walk the server stopped short of an answer is
/// finished-but-short (`9`), every other bound is one the caller set for itself (`0`). Pulled out
/// of the command arm because the distinction is a contract with scripts, and a contract nothing
/// tests is a contract that drifts — especially one whose live case needs an account that happens
/// to be throttled.
fn ran_for(report: &SearchReport, cache: &terabox_core::cache::CacheSide) -> Ran {
    // The cache answered where the drive refused: the command has an answer to show, labelled with
    // its age and with the refusal named beside it, and `0` is the honest number for that. A walk
    // that was refused *after* filling its own rows keeps reporting through `reason` and stays `9`:
    // those rows are the live answer and they came back short.
    if cache.served_instead_of_refusal() {
        return Ran::Clean;
    }
    if report.reason == Some("rate-limited") {
        Ran::Partial
    } else {
        Ran::Clean
    }
}

/// `cache clear` as the user sees it. Counts by account, because the paths are the private part and
/// the thing being reported is how much of the drive this install let go.
fn clear_text(cleared: &terabox_core::cache::Cleared) -> String {
    if cleared.listings == 0 {
        return "the cache held nothing".to_string();
    }
    let rows = cleared
        .accounts
        .iter()
        .map(|(name, listings)| format!("{name}: {listings} listing(s)"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "dropped {} cached listing(s) ({} entries, {}) — {}",
        cleared.listings,
        cleared.entries,
        render::human_bytes(cleared.bytes as u64),
        rows
    )
}

/// The line a cached block is introduced by. Age and coverage are named here rather than left to
/// the rows, because "here is a picture of your drive" and "here is the drive's answer" have to be
/// distinguishable by their first line, not by a field no one reads.
///
/// Coverage comes out of the block itself — `holes` is the store's own count of folders in the asked
/// scope it never listed — and never from a flag the caller passes. A face that could assert "the
/// whole scope" while the store was holding three unlisted folders would be the exact lie this
/// feature was designed against.
fn cached_head(path: &str, served: &terabox_core::cache::CachedBlock) -> String {
    let age = render::age(served.age_secs);
    match served.holes {
        // A folder listing: one folder, seen once, with its age.
        None => format!("from cache ({path}, {age} old)"),
        // A derivation over the store's listings, saying how many it read and — the part a reader
        // cannot infer from a row count — how much of the scope it did not have.
        Some(0) => format!(
            "from {} cached folders, {age} old — every folder in this scope is listed here",
            served.folders
        ),
        Some(holes) => format!(
            "from {} cached folders, {age} old — {} of them were never listed, so this is not the whole scope",
            served.folders, holes
        ),
    }
}

/// What a live answer adds to a served one, in the words the feature is judged by. An empty
/// comparison says so: "no difference" is a fact about the two answers, and leaving the line out
/// would let silence read as a missing feature.
fn diff_line(diff: &terabox_core::cache::Diff) -> String {
    if diff.empty() {
        return "the live answer matches the cache".to_string();
    }
    let mut parts = Vec::new();
    if diff.added > 0 {
        parts.push(format!(
            "+{} matched that the cache did not have",
            diff.added
        ));
    }
    if diff.gone > 0 {
        parts.push(format!("{} cached rows no longer match", diff.gone));
    }
    parts.join(" \u{00b7} ")
}

/// The ask the cache answered instead of the drive. Core wrote the sentence; this only says which
/// answer it stands over, so a served listing cannot be mistaken for a fetched one.
fn refusal_line(refusal: &str) -> String {
    format!("the live ask was refused: {refusal}")
}

/// The one line that says no live ask was made at all — the no-ask tier, and the only place the
/// cache stands alone. Without it a user could read a cached folder as a fetched one, and a
/// `--live` run as a bug.
fn no_ask_line() -> String {
    "nothing was asked: this listing is under ten minutes old (pass --live to ask anyway)"
        .to_string()
}

/// One folder listing as the cache and the drive answered it, in that order: what this install
/// already had, then what the drive said, then what the two differ by. A face that printed the live
/// rows alone would be throwing away the half of the feature that survives a lockout; a face that
/// printed them merged would be telling one story about two different sources.
fn listing_text(read: &terabox_core::cache::ListingRead) -> String {
    let mut lines = Vec::new();
    match &read.cache.cached {
        // Nothing servable: exactly the output `ls` wrote before the cache existed.
        None => {
            if read.entries.is_empty() {
                lines.push(format!("{} is empty", read.path));
            } else {
                lines.extend(read.entries.iter().map(entry_line));
            }
        }
        Some(served) => {
            lines.push(cached_head(&read.path, served));
            if served.entries.is_empty() {
                lines.push(format!("{} is empty", read.path));
            } else {
                lines.extend(served.entries.iter().map(entry_line));
            }
            if !read.cache.asked {
                lines.push(no_ask_line());
            } else if let Some(refusal) = &read.cache.refusal {
                lines.push(refusal_line(refusal));
            } else {
                lines.push(format!("{} — the drive's own answer", read.path));
                lines.extend(read.entries.iter().map(entry_line));
            }
        }
    }
    if let Some(diff) = &read.cache.diff {
        lines.push(diff_line(diff));
    }
    lines.join("\n")
}

/// The whole search answer, in the order its two sources earned it: the question, then the
/// derivation the cache could give (labelled with its coverage), then the drive's own answer or the
/// one line that says why there is none, then what the two differ by.
///
/// The live body is printed **only** when the walk answered. A refusal that left the walk with
/// nothing must not reach the "no matches" line: that is a claim about the drive the walk never got
/// to verify, and the refusal line above it is the whole of what is true.
fn search_read_text(
    key: &str,
    dir: &str,
    recursive: bool,
    folders_only: bool,
    read: &terabox_core::cache::SearchRead,
) -> String {
    // Nothing from the store, nothing refused: the walk's answer alone, in the pre-cache shape.
    // Kept as one function rather than an inline copy so the two paths cannot drift in wording.
    if !read.cache.served() && read.cache.refusal.is_none() {
        return search_live_text(key, dir, recursive, folders_only, &read.report);
    }
    let mut lines = vec![search_head(key, dir, recursive, folders_only)];
    if let Some(served) = &read.cache.cached {
        lines.push(cached_head(dir, served));
        lines.extend(served.entries.iter().map(search_entry_line));
        if !read.cache.asked {
            lines.push(no_ask_line());
        } else if let Some(refusal) = &read.cache.refusal {
            lines.push(refusal_line(refusal));
        }
    }
    if read.cache.asked && read.cache.refusal.is_none() {
        lines.extend(search_body(folders_only, &read.report));
    }
    if let Some(diff) = &read.cache.diff {
        lines.push(diff_line(diff));
    }
    lines.join("\n")
}

/// The question line, before either answer. A result row only means something against the ask that
/// found it, so this is the first line of every search answer, cached or live.
fn search_head(key: &str, dir: &str, recursive: bool, folders_only: bool) -> String {
    let scope = if recursive {
        format!("under {dir} (recursive)")
    } else {
        format!("in {dir} (this folder only)")
    };
    // The restriction is part of the question: a file-less answer must read as "no folders
    // matched", not "nothing matched".
    let restriction = if folders_only { " (folders only)" } else { "" };
    format!("search \"{key}\" {scope}{restriction}")
}

/// One search answered by the drive alone, in the shape it has always had. The no-cache path and
/// every test of the walk's own wording goes through here; a read that involved the cache goes
/// through [`search_read_text`], which is the same two pieces with the derivation in front.
/// One search answered by the drive alone, in the shape it has always had. Reached from
/// [`search_read_text`] whenever the store had nothing to show, so the cold case and the warm one
/// share their wording rather than maintaining two descriptions of the same answer.
fn search_live_text(
    key: &str,
    dir: &str,
    recursive: bool,
    folders_only: bool,
    report: &SearchReport,
) -> String {
    let mut lines = vec![search_head(key, dir, recursive, folders_only)];
    lines.extend(search_body(folders_only, report));
    lines.join("\n")
}

/// What the walk brought back: its rows, or the count it asked past, or the verified "no matches" —
/// then the bound that stopped it, because a partial answer must never read as the whole truth.
fn search_body(folders_only: bool, report: &SearchReport) -> Vec<String> {
    let mut lines = Vec::new();
    if report.entries.is_empty() {
        // An empty answer must say what was asked. seen > 0: the server named matches and
        // none survived the filter — name the count, and name folders when that was the
        // restriction. seen == 0 with a truncation (--limit 0) never asked at all, so
        // "no matches" would claim an absence it did not verify; seen == 0 without one is
        // the server's own exhausted answer, the only verified "no matches".
        lines.push(if report.seen > 0 {
            if folders_only {
                format!("no folders among the {} matches asked", report.seen)
            } else {
                format!("nothing kept among the {} matches asked", report.seen)
            }
        } else if report.truncated {
            "nothing kept: the walk stopped before holding a match".to_string()
        } else {
            "no matches".to_string()
        });
    } else {
        lines.extend(report.entries.iter().map(search_entry_line));
    }
    if report.truncated {
        // A refusal is not a bound the caller set: raising --limit cannot help it, and the rows
        // above are the pages that were paid for. The sentence naming the stop is core's, so the
        // code and the seconds already waited cannot be re-worded by a face.
        let note = match report.reason {
            Some("rate-limited") => format!(
                "stopped at page {} of {}: {}",
                report.pages,
                terabox_core::ops::SEARCH_MAX_PAGES,
                report
                    .stopped_by
                    .as_deref()
                    .unwrap_or("api/search refused to go on asking"),
            ),
            // The request budget, not the caller's cap: raising --limit cannot help this one,
            // so the note must not suggest it. The numbers come from core's constants so the
            // stated bound cannot drift from the walk that enforces it.
            Some("page-cap") => format!(
                "the request budget was reached ({} matches asked over {} pages of {}); not every match was asked for",
                report.seen,
                terabox_core::ops::SEARCH_MAX_PAGES,
                terabox_core::ops::SEARCH_PAGE_SIZE
            ),
            // "limit", or a bound core has not named yet: either way more may remain.
            _ => "more matches may remain; raise --limit to ask for more".to_string(),
        };
        lines.push(render::dim(&note));
        if report.reason == Some("rate-limited") {
            // The same figure the error's hint gives, from the same constant: one place writes it.
            lines.push(render::dim(terabox_core::error::RATE_LIMIT_HINT));
        }
    }
    lines
}

async fn auth(
    ops: &Ops,
    out: &render::Out,
    action: &AuthAction,
    account: Option<&str>,
) -> Result<()> {
    match action {
        AuthAction::Login {
            password_stdin,
            code,
            save_password,
            profile,
            force,
        } => {
            login(
                ops,
                out,
                &LoginRequest {
                    account,
                    profile: profile.as_deref(),
                    force: *force,
                    password_stdin: *password_stdin,
                    code: code.as_deref(),
                    save_password: *save_password,
                },
            )
            .await
        }
        AuthAction::Status { all: false } => {
            let status = ops.auth_status(account).await?;
            out.emit(&status, || status_text(&status));
            Ok(())
        }
        AuthAction::Status { all: true } => {
            let rows = status_rows(&ops.auth_status_all().await?);
            out.emit(&rows, || statuses_text(&rows));
            Ok(())
        }
        AuthAction::List => {
            let rows: Vec<ProfileRow> = ops.auth_list()?.iter().map(ProfileRow::new).collect();
            out.emit(&rows, || profiles_text(&rows));
            Ok(())
        }
        AuthAction::Switch { name } => {
            let name = ops.auth_switch(name)?;
            out.emit(&serde_json::json!({"active": name}), || {
                format!("active account: {name}")
            });
            Ok(())
        }
        AuthAction::Logout { name, all } => {
            let removed = ops.auth_logout(name.as_deref().or(account), *all)?;
            out.emit(&serde_json::json!({"logged_out": removed}), || {
                logout_text(&removed)
            });
            Ok(())
        }
        AuthAction::Pending => report_pending(ops, out, account, None).await,
    }
}

/// The name a login writes: `--as` says so, and `--account` on `auth login` means the same thing —
/// "this is the account I am signing into". Nothing said means a derived name, decided in core.
fn login_target(profile: Option<&str>, account: Option<&str>) -> Option<String> {
    profile
        .map(str::to_string)
        .or_else(|| account.map(str::to_string))
}

/// `auth list` as the user sees it. The account is masked exactly as `auth status` masks it, so the
/// listing is safe to paste into an issue or a chat log; the profile name is not masked because it is
/// the thing the user types.
#[derive(serde::Serialize)]
struct ProfileRow {
    profile: String,
    account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    active: bool,
    signed_in: bool,
    signed_in_at: Option<i64>,
    secret_store: &'static str,
    save_password: bool,
}

impl ProfileRow {
    fn new(info: &terabox_core::ops::ProfileInfo) -> Self {
        Self {
            profile: info.profile.clone(),
            account: mask_identity(&info.email),
            username: info.username.clone(),
            active: info.active,
            signed_in: info.signed_in,
            signed_in_at: info.signed_in_at,
            secret_store: info.secret_store,
            save_password: info.save_password,
        }
    }
}

/// One row of the listing. Columns are fixed-width because a list of accounts is scanned for the
/// `*active*` marker, not read word by word.
fn profiles_text(rows: &[ProfileRow]) -> String {
    if rows.is_empty() {
        return "no accounts registered: terabox auth login --as <name>".to_string();
    }
    rows.iter()
        .map(|row| {
            let session = match (row.signed_in, row.signed_in_at) {
                (true, Some(at)) => format!(
                    "session {} old",
                    render::age(now_unix().saturating_sub(at.max(0) as u64))
                ),
                (true, None) => "session present".to_string(),
                // A profile registered by a login that stopped at a challenge: no name in the list
                // should look like a usable account when it is not one.
                (false, _) => "no session (challenge unfinished)".to_string(),
            };
            let password = if row.save_password {
                ", password saved"
            } else {
                ""
            };
            let marker = if row.active { "  *active*" } else { "" };
            let label = match &row.username {
                Some(u) => format!("{} ({u})", row.profile),
                None => row.profile.clone(),
            };
            format!(
                "{:<24} {:<30} {:<13} {session}{password}{marker}",
                label, row.account, row.secret_store,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `auth status --all`, one row per profile, each carrying its own answer. Flat, because a reader of
/// this command is deciding *which* account to fix.
#[derive(serde::Serialize)]
struct StatusRow {
    profile: String,
    account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    username: Option<String>,
    active: bool,
    valid: bool,
    error: Option<String>,
    tier: Option<String>,
    quota_used: Option<u64>,
    quota_total: Option<u64>,
    signed_in_at: Option<i64>,
    secret_store: &'static str,
}

impl StatusRow {
    fn new(row: &terabox_core::ops::ProfileStatus) -> Self {
        Self {
            profile: row.profile.clone(),
            account: mask_identity(&row.email),
            username: row.username.clone(),
            active: row.active,
            valid: row.valid,
            error: row.error.clone(),
            tier: row.tier.clone(),
            quota_used: row.quota_used,
            quota_total: row.quota_total,
            signed_in_at: row.signed_in_at,
            secret_store: row.secret_store,
        }
    }
}

fn statuses_text(rows: &[StatusRow]) -> String {
    if rows.is_empty() {
        return "no accounts registered: terabox auth login --as <name>".to_string();
    }
    rows.iter()
        .map(|row| {
            let label = match &row.username {
                Some(u) => format!("{} ({u})", row.profile),
                None => row.profile.clone(),
            };
            let head = format!(
                "{:<24}{}",
                label,
                if row.active { "  *active*" } else { "" }
            );
            if !row.valid {
                return format!(
                    "{head}  {}: secrets in {}",
                    row.error.as_deref().unwrap_or("unusable"),
                    row.secret_store
                );
            }
            let quota = match (row.quota_used, row.quota_total) {
                (Some(used), Some(total)) => format!(
                    "{} of {} used",
                    render::human_bytes(used),
                    render::human_bytes(total)
                ),
                _ => "quota unknown".to_string(),
            };
            format!(
                "{head}  tier {}, quota {quota}, signed in {}, secrets {}",
                row.tier.as_deref().unwrap_or("unknown"),
                row.signed_in_at
                    .map(|at| render::age(now_unix().saturating_sub(at.max(0) as u64)))
                    .unwrap_or_else(|| "never".to_string()),
                row.secret_store,
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Map the core rows into the masked face rows, shared by `auth status --all` and its tests.
fn status_rows(rows: &[terabox_core::ops::ProfileStatus]) -> Vec<StatusRow> {
    rows.iter().map(StatusRow::new).collect()
}

fn logout_text(removed: &[String]) -> String {
    if removed.is_empty() {
        return "nothing to log out: no account was selected".to_string();
    }
    let mut lines = vec![format!(
        "logged out {}: {}",
        if removed.len() == 1 {
            "profile"
        } else {
            "profiles"
        },
        removed.join(", ")
    )];
    lines.push(
        "its session and stored password are deleted; run `terabox auth switch <name>` to \
                point the install at an account again"
            .to_string(),
    );
    lines.join("\n")
}

/// What `auth login` was asked to do. A struct because the command carries three flags and two
/// options of the same type: passed positionally, a `force` and a `save_password` are one argument
/// reorder away from being swapped.
struct LoginRequest<'a> {
    /// The global `--account`, which on this command means the same as `--as`.
    account: Option<&'a str>,
    profile: Option<&'a str>,
    force: bool,
    password_stdin: bool,
    code: Option<&'a str>,
    save_password: bool,
}

/// One TTY attempt loop, so a code or captcha answer continues the same login rather than making
/// the user re-run. Bound, so a server that keeps refusing cannot spin forever.
async fn login(ops: &Ops, out: &render::Out, request: &LoginRequest<'_>) -> Result<()> {
    let &LoginRequest {
        account,
        profile,
        force,
        password_stdin,
        code: code_arg,
        save_password,
    } = request;
    let target = login_target(profile, account);
    // Held locally, never in a global: a captcha answer has to resubmit credentials, and a login
    // resumed with --code alone does not have them.
    let mut password = None;
    let mut step = match code_arg {
        Some(code) => {
            let (name, step) = ops.auth_resume_code(target.as_deref(), code).await?;
            (name, step)
        }
        None => {
            // A named profile already knows its address, so refreshing a dead session is one line
            // and no prompt — which is the whole point of the `--force`-free re-login path.
            let email = match target
                .as_deref()
                .and_then(|name| ops.registered_email(name))
            {
                Some(email) => email,
                None => prompt::email(None)?,
            };
            let secret = prompt::password(password_stdin)?;
            password = Some(secret.clone());
            ops.auth_login(&email, target.as_deref(), force, &secret, save_password)
                .await?
        }
    };

    for _ in 0..3 {
        let (name, current) = step;
        match current {
            LoginStep::Authenticated(session) => {
                let signed = SignedIn {
                    profile: name,
                    email: mask_identity(&session.email),
                    secret_store: ops.store_label(&session.email),
                    signed_in_at: session.saved_at,
                };
                out.emit(&signed, || signed.text());
                return Ok(());
            }
            LoginStep::NeedsCode { .. } => {
                if !prompt::has_tty() {
                    report_pending(ops, out, Some(&name), None).await?;
                    return Ok(());
                }
                let code = prompt::line("Verification code: ")?;
                step = ops.auth_resume_code(Some(&name), &code).await?;
            }
            LoginStep::NeedsCaptcha { image, saved_to } => {
                match (prompt::has_tty(), password.as_deref()) {
                    (true, Some(secret)) => {
                        captcha::show(&image, &saved_to);
                        let answer = prompt::line("Captcha: ")?;
                        step = ops
                            .auth_captcha(Some(&name), secret, &answer, save_password)
                            .await?;
                    }
                    _ => {
                        report_pending(ops, out, Some(&name), Some(&saved_to)).await?;
                        return Ok(());
                    }
                }
            }
        }
    }
    Err(TeraBoxError::ChallengeUnresolvable)
}

/// Report the challenge the server left behind, reading its real expiry from the stored record
/// rather than a made-up one. Named by profile because a headless resume has to be typeable: the
/// account is chosen by name now, not by whichever address happens to be in the config.
async fn report_pending(
    ops: &Ops,
    out: &render::Out,
    account: Option<&str>,
    image_path: Option<&str>,
) -> Result<()> {
    let (profile, pending) = ops.auth_pending(account).await?;
    let report = PendingReport {
        profile,
        pending: pending
            .iter()
            .map(|pending| Pending {
                kind: match pending.kind {
                    ChallengeKind::Code => "code",
                    ChallengeKind::Captcha => "captcha",
                },
                expires_at: pending.expires_at,
                image_path: image_path.map(str::to_string),
            })
            .next(),
    };
    out.emit(&report, || report.text());
    Ok(())
}

#[derive(serde::Serialize)]
struct SignedIn {
    profile: String,
    email: String,
    secret_store: &'static str,
    signed_in_at: i64,
}

impl SignedIn {
    fn text(&self) -> String {
        format!(
            "signed in as {} (profile: {}, now active; secrets: {})",
            self.email, self.profile, self.secret_store
        )
    }
}

#[derive(serde::Serialize)]
struct Pending {
    kind: &'static str,
    expires_at: i64,
    image_path: Option<String>,
}

#[derive(serde::Serialize)]
struct PendingReport {
    /// The profile the challenge belongs to, so the resume command can name it.
    profile: String,
    pending: Option<Pending>,
}

/// One drive entry as a listing row, shared by `ls` and `search` so the two cannot drift apart:
/// a match and a listed file are the same kind of thing and must read as the same line.
fn entry_line(e: &terabox_core::ops::Entry) -> String {
    // A directory is marked by a trailing slash as well as by `d` in the size column.
    // Presentation only: the JSON face keeps the name as the drive stores it, so a slash
    // never becomes part of a path a caller hands back.
    let name = if e.is_dir {
        format!("{}/", e.name)
    } else {
        e.name.clone()
    };
    render::row(e.is_dir, Some(e.size), e.mtime, name, "")
}

/// A search match is a place, not just a name: a recursive answer spans folders, so the row
/// carries the full path — the basedir a match lives in is the point of the answer. The
/// listing keeps bare names because its header already names the folder; a search's header
/// names the question's scope, which is not where each match sits.
fn search_entry_line(e: &terabox_core::ops::Entry) -> String {
    let path = if e.is_dir {
        format!("{}/", e.path)
    } else {
        e.path.clone()
    };
    render::row(e.is_dir, Some(e.size), e.mtime, path, "")
}

fn pending_text(report: &PendingReport) -> String {
    match &report.pending {
        Some(p) => {
            let mut lines = vec![format!(
                "TeraBox wants a {} challenge for account \"{}\", due {}.",
                p.kind, report.profile, p.expires_at
            )];
            if let Some(path) = &p.image_path {
                lines.push(format!("captcha image: {path}"));
            }
            lines.push(match p.kind {
                "captcha" => format!("answer it with `terabox auth login --account {}` on a machine with a TTY, or re-run with --save-password", report.profile),
                _ => format!("finish with: terabox auth login --account {} --code <CODE>", report.profile),
            });
            lines.join("\n")
        }
        None => format!("no pending challenge for account \"{}\"", report.profile),
    }
}

impl PendingReport {
    fn text(&self) -> String {
        pending_text(self)
    }
}

fn status_text(status: &AccountStatus) -> String {
    let quota = match (status.quota_used, status.quota_total) {
        (Some(used), Some(total)) => {
            format!(
                "{} of {} used",
                render::human_bytes(used),
                render::human_bytes(total)
            )
        }
        _ => "quota unknown".to_string(),
    };
    let mut lines = vec![format!("account: {}", status.profile)];
    if let Some(username) = &status.username {
        lines.push(format!("username: {username}"));
    }
    lines.push(format!("tier: {}", status.tier));
    lines.push(format!("quota: {quota}"));
    lines.push(format!("signed in at: {}", status.signed_in_at));
    lines.push(format!("secrets: {}", status.secret_store));
    lines.join("\n")
}

/// The folder-tail note for digest disagreements, naming each recognized form by count rather than
/// one flat mismatch total. Only non-zero kinds are named. Whatever the form, the record does not
/// describe the served bytes, so these are complete transfers, not damaged ones — the note says so
/// in the same breath as the counts. `None` when nothing disagreed.
fn mismatch_note(
    files: impl Iterator<Item = (bool, Option<terabox_core::digest::Md5Provenance>)>,
    thing: &str,
    fault: &str,
) -> Option<String> {
    let mut block_list = 0usize;
    let mut unknown = 0usize;
    for (mismatched, provenance) in files {
        if !mismatched {
            continue;
        }
        if provenance == Some(terabox_core::digest::Md5Provenance::BlockList) {
            block_list += 1;
        } else {
            unknown += 1;
        }
    }
    if block_list + unknown == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if block_list > 0 {
        parts.push(format!(
            "{block_list} carry the chunked upload's block-list record"
        ));
    }
    if unknown > 0 {
        parts.push(format!(
            "{unknown} hash differently with no recognized form"
        ));
    }
    Some(format!(
        "note: {} — those records do not describe the bytes served, so these are complete {thing}, \
         not {fault} ones",
        parts.join(" and ")
    ))
}

/// The tail of a `get`: one line for a file, counts for a folder.
///
/// A single file keeps the `source → target` form, so pulling one known path reads exactly as it did
/// before folders existed. Digest disagreements collapse into
/// one note instead of N, because they are the norm rather than a fault: the drive's recorded md5 is
/// a creation record, not a digest of the bytes its download endpoint serves, so it cannot verify a
/// download (see `transfer`). The note names the form when it is recognized.
fn report_text(report: &Report, elapsed: std::time::Duration) -> String {
    if report.kind == Kind::File {
        let outcome = &report.files[0];
        let size = render::human_bytes(outcome.bytes);
        let state = match outcome.disposition {
            transfer::Disposition::AlreadyComplete => {
                return format!(
                    "already there: {} ({size}) — --force to re-fetch",
                    outcome.target.display()
                );
            }
            transfer::Disposition::Downloaded => format!(
                "{} → {} ({size}{})",
                report.path,
                outcome.target.display(),
                if outcome.md5_matched == Some(true) {
                    ", md5 verified"
                } else {
                    ""
                }
            ),
        };
        let mut lines = vec![state];
        if outcome.md5_matched == Some(false) {
            let note = if outcome.md5_provenance
                == Some(terabox_core::digest::Md5Provenance::BlockList)
            {
                format!(
                    "note: these bytes hash to {}, the drive records {} — that record is the chunked \
                     upload's block-list digest, not the content hash; this download is complete, \
                     not truncated",
                    outcome.md5.clone().unwrap_or_default(),
                    outcome.md5_expected.clone().unwrap_or_default()
                )
            } else {
                format!(
                    "note: these bytes hash to {}, the drive records {} — the recorded md5 does not \
                     describe the bytes served, so this download is complete, not truncated",
                    outcome.md5.clone().unwrap_or_default(),
                    outcome.md5_expected.clone().unwrap_or_default()
                )
            };
            lines.push(note);
        }
        return lines.join("\n");
    }

    // A folder's per-file lines were already printed as each finished, so only the tail is rendered
    // here; reprinting them would double every line of a large tree.
    let mut lines: Vec<String> = Vec::new();
    let fetched = report
        .files
        .iter()
        .filter(|o| o.disposition == transfer::Disposition::Downloaded)
        .count();
    let skipped = report.files.len() - fetched;
    let total = report.files.iter().map(|o| o.bytes).sum::<u64>();
    if let Some(note) = mismatch_note(
        report
            .files
            .iter()
            .map(|o| (o.md5_matched == Some(false), o.md5_provenance)),
        "downloads",
        "truncated",
    ) {
        lines.push(note);
    }
    lines.push(format!(
        "{} files (+{} fetched, ={} already there), {} in {} ({} avg), {} failed",
        report.files.len(),
        fetched,
        skipped,
        render::human_bytes(total),
        render::remaining(elapsed),
        render::rate_line(if elapsed.is_zero() {
            0.0
        } else {
            total as f64 / elapsed.as_secs_f64()
        }),
        report.failures.len()
    ));
    lines.join("\n")
}

/// A push's report in words. The file side names both ends of the move; the folder side is only the
/// tail, because a folder's per-file lines were printed as each one landed and reprinting them would
/// double every line of a large tree.
fn put_text(report: &terabox_core::ops::PutReport, elapsed: std::time::Duration) -> String {
    use terabox_core::ops::Kind;
    if report.kind == Kind::File {
        let Some(outcome) = report.files.first() else {
            // No file delivered. A skip is the resume's answer — the name and length already in
            // the drive — and reads as done, not as an empty success. If something failed, the
            // failure is the report — saying "nothing to upload" over a named refusal would hide
            // the whole answer from a human while `--json` carries it fine.
            if let Some(path) = report.skipped.first() {
                return format!(
                    "already there: {path} — the drive holds a file of this length; --force to upload it again"
                );
            }
            if report.failures.is_empty() {
                return format!("{}: nothing to upload", report.dir);
            }
            return report
                .failures
                .iter()
                .map(|f| format!("{}: {}", f.path, f.reason))
                .collect::<Vec<_>>()
                .join("\n");
        };
        // No base, so the one line a single-file push writes names the file in full: with nothing
        // before it to state where the bytes came from, a shortened path would be the only answer
        // missing from the report.
        let mut lines = vec![render::upload_line(outcome, None)];
        if outcome.md5_matched == Some(false) {
            let note = if outcome.md5_provenance
                == Some(terabox_core::digest::Md5Provenance::BlockList)
            {
                format!(
                    "note: the drive recorded {} — exactly the block-list digest of the blocks we \
                     sent, the expected record for a chunked upload; these bytes hash to {}. The \
                     upload is complete, not damaged",
                    outcome.md5.clone().unwrap_or_default(),
                    outcome.md5_expected.clone().unwrap_or_default()
                )
            } else {
                format!(
                    "note: these bytes hash to {}, the drive recorded {} — the recorded md5 does not \
                     describe the bytes served, so this upload is complete, not damaged",
                    outcome.md5_expected.clone().unwrap_or_default(),
                    outcome.md5.clone().unwrap_or_default()
                )
            };
            lines.push(note);
        }
        return lines.join("\n");
    }

    let total = report.files.iter().map(|o| o.bytes).sum::<u64>();
    let resumed: u64 = report.files.iter().map(|o| o.resumed_blocks).sum();
    let skipped = report.skipped.len();
    let mut lines: Vec<String> = Vec::new();
    if let Some(note) = mismatch_note(
        report
            .files
            .iter()
            .map(|o| (o.md5_matched == Some(false), o.md5_provenance)),
        "uploads",
        "damaged",
    ) {
        lines.push(note);
    }
    lines.push(format!(
        "{} files to {}, {} sent in {} ({} avg), {} resumed, {skipped} already there, {} failed",
        report.files.len(),
        report.dir,
        render::human_bytes(total),
        render::remaining(elapsed),
        render::rate_line(if elapsed.is_zero() {
            0.0
        } else {
            total as f64 / elapsed.as_secs_f64()
        }),
        resumed,
        report.failures.len()
    ));
    lines.join("\n")
}

/// Human summary of a `--dry-run` plan for `get` or `put`.
fn dry_run_text(report: &DryRunReport) -> String {
    let cmd = match report.direction {
        DryRunDirection::Download => "get",
        DryRunDirection::Upload => "put",
    };
    let mut lines = vec![format!(
        "dry run ({cmd}): {} → {}",
        report.source, report.destination
    )];
    for folder in &report.folders_to_create {
        lines.push(format!("mkdir {folder}"));
    }
    let dest = std::path::Path::new(&report.destination);
    for item in &report.items {
        let size = item
            .bytes
            .map(|b| format!(" ({})", render::human_bytes(b)))
            .unwrap_or_default();
        let label = match report.direction {
            DryRunDirection::Download => {
                render::rel(Some(dest), std::path::Path::new(&item.target))
            }
            DryRunDirection::Upload => format!("{} → {}", item.source, item.target),
        };
        let reason = item
            .reason
            .as_deref()
            .map(|r| format!(" — {r}"))
            .unwrap_or_default();
        let line = match item.action {
            DryRunAction::Transfer => format!("+ {label}{size}"),
            DryRunAction::Overwrite => format!("~ {label}{size}{reason}"),
            DryRunAction::Skip => format!("= {label}{size}{reason}"),
            DryRunAction::Collision => format!("! {label}{size}{reason}"),
        };
        lines.push(line);
    }
    for failure in &report.failures {
        lines.push(format!("! {}: {}", failure.path, failure.reason));
    }
    let verb = match report.direction {
        DryRunDirection::Download => "download",
        DryRunDirection::Upload => "upload",
    };
    let mut summary = format!(
        "would {verb} {} file(s) ({}), skip {} ({})",
        report.transfer_files,
        render::human_bytes(report.transfer_bytes),
        report.skipped_files,
        render::human_bytes(report.skipped_bytes),
    );
    if report.collisions > 0 {
        summary.push_str(&format!(", {} collision(s)", report.collisions));
    }
    if !report.folders_to_create.is_empty() {
        summary.push_str(&format!(
            ", create {} folder(s)",
            report.folders_to_create.len()
        ));
    }
    if !report.failures.is_empty() {
        summary.push_str(&format!(", {} failure(s)", report.failures.len()));
    }
    lines.push(render::dim(&summary));
    lines.join("\n")
}

#[derive(serde::Serialize)]
struct BatchGetEntry {
    source: String,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct BatchGetReport {
    total: usize,
    succeeded: usize,
    failed: usize,
    cancelled: bool,
    entries: Vec<BatchGetEntry>,
}

impl BatchGetReport {
    fn new(total: usize, entries: Vec<BatchGetEntry>, cancelled: bool) -> Self {
        let succeeded = entries
            .iter()
            .filter(|e| e.error.is_none() && e.report.as_ref().is_some_and(Report::complete))
            .count();
        let failed = entries.len().saturating_sub(succeeded);
        Self {
            total,
            succeeded,
            failed,
            cancelled,
            entries,
        }
    }

    fn complete(&self) -> bool {
        !self.cancelled && self.succeeded == self.total && self.failed == 0
    }
}

fn batch_report_text(batch: &BatchGetReport, total_elapsed: std::time::Duration) -> String {
    let mut blocks = Vec::with_capacity(batch.entries.len() + 1);
    for (idx, entry) in batch.entries.iter().enumerate() {
        let header = format!("[{}/{}] {}", idx + 1, batch.total, entry.source);
        if let Some(report) = &entry.report {
            let elapsed = std::time::Duration::from_millis(entry.elapsed_ms);
            blocks.push(format!("{header}\n{}", report_text(report, elapsed)));
        } else if let Some(err) = &entry.error {
            blocks.push(format!("{header}\n! {err}"));
        }
    }
    let mut summary = format!(
        "batch: {}/{} source(s) complete in {:.1}s",
        batch.succeeded,
        batch.total,
        total_elapsed.as_secs_f64()
    );
    if batch.failed > 0 {
        summary.push_str(&format!(", {} failed", batch.failed));
    }
    if batch.cancelled {
        summary.push_str(", cancelled");
    }
    blocks.push(render::dim(&summary));
    blocks.join("\n\n")
}

#[derive(serde::Serialize)]
struct BatchDryRunEntry {
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<DryRunReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct BatchDryRunReport {
    total: usize,
    succeeded: usize,
    failed: usize,
    cancelled: bool,
    entries: Vec<BatchDryRunEntry>,
}

impl BatchDryRunReport {
    fn new(total: usize, entries: Vec<BatchDryRunEntry>, cancelled: bool) -> Self {
        let succeeded = entries
            .iter()
            .filter(|e| e.error.is_none() && e.report.as_ref().is_some_and(DryRunReport::complete))
            .count();
        let failed = entries.len().saturating_sub(succeeded);
        Self {
            total,
            succeeded,
            failed,
            cancelled,
            entries,
        }
    }

    fn complete(&self) -> bool {
        !self.cancelled && self.succeeded == self.total && self.failed == 0
    }
}

fn batch_dry_run_text(batch: &BatchDryRunReport) -> String {
    let mut blocks = Vec::with_capacity(batch.entries.len() + 1);
    for (idx, entry) in batch.entries.iter().enumerate() {
        let header = format!("[{}/{}] {}", idx + 1, batch.total, entry.source);
        if let Some(report) = &entry.report {
            blocks.push(format!("{header}\n{}", dry_run_text(report)));
        } else if let Some(err) = &entry.error {
            blocks.push(format!("{header}\n! {err}"));
        }
    }
    let mut summary = format!(
        "batch dry run: {}/{} source(s) ready",
        batch.succeeded, batch.total
    );
    if batch.failed > 0 {
        summary.push_str(&format!(", {} failed", batch.failed));
    }
    if batch.cancelled {
        summary.push_str(", cancelled");
    }
    blocks.push(render::dim(&summary));
    blocks.join("\n\n")
}

/// Every incomplete transfer, as a table: dates and byte counts dimmed like a listing's, the state
/// word and the path bright because those are the two things a reader acts on.
fn transfers_text(jobs: &[transfer::Job]) -> String {
    if jobs.is_empty() {
        return "no incomplete transfers".to_string();
    }
    let mut lines = Vec::new();
    for job in jobs {
        lines.push(job_line(job));
    }
    lines.push(render::dim(&format!("{} incomplete", jobs.len())));
    lines.join("\n")
}

fn job_line(job: &transfer::Job) -> String {
    let age = job
        .age_secs
        .map(render::age)
        .unwrap_or_else(|| "?".to_string());
    let mut got = render::human_bytes(job.bytes_present);
    if let Some(expected) = job.expected {
        got.push_str(&format!(" of {}", render::human_bytes(expected)));
    }
    if job.direction == transfer::Direction::Upload {
        if job.expected.is_some() {
            got.push_str(" (blocks)");
        }
        let word = if job.state == transfer::State::WillRefetch {
            "will re-upload"
        } else {
            state_word(job.state)
        };
        let path_col = match (&job.local, &job.target) {
            (Some(local), Some(target)) => {
                format!("  {} → {}", local.display(), target.display())
            }
            (None, Some(target)) => format!("  {}", target.display()),
            _ => "  (corrupt manifest)".to_string(),
        };
        return format!(
            "{}  {}  upload · {word}{path_col}",
            render::dim(&render::right(&age, 6)),
            render::dim(&got),
        );
    }
    // A spanned row's number is the sum of finished spans, so say so: the file itself is the full
    // preallocated size and a bare figure would be read against it.
    if job.spanned {
        got.push_str(" (spans done)");
    }
    format!(
        "{}  {}  {}{}",
        render::dim(&render::right(&age, 6)),
        render::dim(&got),
        state_word(job.state),
        job.target
            .as_ref()
            .map(|t| format!("  {}", t.display()))
            .unwrap_or_else(|| "  (no manifest)".to_string())
    )
}

fn state_word(state: transfer::State) -> &'static str {
    match state {
        transfer::State::Resumable => "resumable",
        transfer::State::WillRefetch => "will re-fetch",
        transfer::State::ReadyToFinish => "ready to finish",
        transfer::State::Orphaned => "orphaned",
        transfer::State::Unclaimed => "unclaimed",
    }
}

async fn transfers(ops: &Ops, out: &render::Out, action: &TransfersAction) -> Result<()> {
    match action {
        TransfersAction::List => {
            let jobs = ops.transfers();
            out.emit(&jobs, || transfers_text(&jobs));
            Ok(())
        }
        TransfersAction::Clean { older_than, force } => {
            let plan = ops.transfers_prune_plan(*older_than, *force);
            // Names before deletions, and only the keys that were just named get removed. A human
            // sees what is about to go; `--json` gets the whole document after the fact, since a
            // script calling clean is asking for it.
            if !out.json && !plan.removed.is_empty() {
                println!("{}", named_text(&plan, *older_than));
            }
            let keys: Vec<String> = plan.removed.iter().map(|job| job.key.clone()).collect();
            ops.transfers_prune(&keys)?;
            out.emit(&plan, || removed_text(&plan, *older_than));
            Ok(())
        }
    }
}

/// The prune plan, printed while it is still only a plan.
fn named_text(plan: &terabox_core::ops::Cleanup, older_than: std::time::Duration) -> String {
    let mut lines = vec![format!(
        "removing {}, older than {}:",
        plan.removed.len(),
        render::age(older_than.as_secs())
    )];
    for job in &plan.removed {
        lines.push(job_line(job));
    }
    lines.extend(refused_lines(plan));
    lines.join("\n")
}

/// The same plan once the removals happened.
fn removed_text(plan: &terabox_core::ops::Cleanup, older_than: std::time::Duration) -> String {
    let mut lines = if plan.removed.is_empty() {
        vec![format!(
            "nothing older than {}",
            render::age(older_than.as_secs())
        )]
    } else {
        vec![format!("removed {}", plan.removed.len())]
    };
    if plan.removed.is_empty() {
        lines.extend(refused_lines(plan));
    }
    lines.join("\n")
}

/// Rows the cutoff passed over but the command declined to delete anyway — each one a download that
/// is still worth something, so they belong on the same screen as the deletions.
fn refused_lines(plan: &terabox_core::ops::Cleanup) -> Vec<String> {
    plan.refused
        .iter()
        .map(|refusal| {
            let target = refusal
                .target
                .as_ref()
                .map(|t| t.display().to_string())
                .unwrap_or_else(|| refusal.key.clone());
            format!("kept {target}: {}", refusal.reason)
        })
        .collect()
}

/// A share report. The expiry leads because a link that is about to disappear changes what the user
/// does next, and a share without one says so rather than staying silent.
fn share_text(info: &ShareInfo) -> String {
    let mut lines = Vec::new();
    if let Some(header) = share_header(info) {
        lines.push(header);
    }
    match info.expires_at {
        Some(expires_at) => {
            let left = expires_at.saturating_sub(now_unix());
            lines.push(format!(
                "EXPIRES {} — {}d {}h left. Copy anything you need before then.",
                render::date(expires_at),
                left / 86_400,
                (left % 86_400) / 3_600
            ));
        }
        None => lines.push("expires: not set".to_string()),
    }
    if !info.entries.is_empty() {
        lines.push(share_summary_line(info));
    }
    lines.push(String::new());
    // Root entries sit flush with the name column: the header above them already stands for the root
    // of the tree, so a connector on every top-level row reads as one level of indent too many.
    for entry in &info.entries {
        row_lines(entry, "", &mut lines);
    }
    lines.join("\n")
}

/// What the share is called. `shorturlinfo` does not always answer with a title, and a header that
/// fell back to the bare word `share` said nothing about which link was being listed. So the fallback
/// is the wording the site itself uses for a titleless share: its first entry, plus how many more
/// there are. No title and nothing listed leaves no header rather than an invented one.
fn share_header(info: &ShareInfo) -> Option<String> {
    if let Some(title) = info
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return Some(match info.file_count {
            Some(count) if count > 0 => format!("{title} ({count} top-level item(s))"),
            _ => title.to_string(),
        });
    }
    let first = info.entries.first()?;
    Some(match info.file_count {
        Some(count) if count > 1 => format!("{} + {} more", first.name, count - 1),
        _ => first.name.clone(),
    })
}

fn share_summary_line(info: &ShareInfo) -> String {
    if info.complete {
        if info.folders_seen > 0 {
            format!(
                "total: {} ({} B) across {} file(s), {} folder(s)",
                render::human_bytes(info.total_bytes),
                info.total_bytes,
                info.files_seen,
                info.folders_seen
            )
        } else {
            format!(
                "total: {} ({} B) across {} file(s)",
                render::human_bytes(info.total_bytes),
                info.total_bytes,
                info.files_seen
            )
        }
    } else {
        format!(
            "total (preview): {}+ across {}+ file(s), {}+ folder(s) (pass --full for exact total)",
            render::human_bytes(info.total_bytes),
            info.files_seen,
            info.folders_seen
        )
    }
}

/// One entry and everything below it, in tree order. `prefix` is the tree drawing belonging to this
/// row — empty at the root, otherwise `├── ` or `└── ` plus whatever its ancestors left hanging. It
/// goes **inside** the name column, which is what keeps the size and date columns in one place at
/// every depth instead of shunting them rightward as the listing nests.
fn row_lines(entry: &ShareEntry, prefix: &str, lines: &mut Vec<String>) {
    let name = if entry.is_dir {
        format!("{}/", entry.name)
    } else {
        entry.name.clone()
    };
    // Both notes describe this one folder, so they trail its name instead of taking a line of
    // their own — a separate line reads as an entry that exists.
    let note = if entry.unexpanded {
        "  (not listed)"
    } else if entry.truncated {
        "  … more"
    } else {
        ""
    };
    lines.push(render::row(
        entry.is_dir,
        entry.size,
        entry.mtime,
        format!("{prefix}{name}"),
        note,
    ));

    // What this row hands down to its children: a closed branch stops drawing, so it hands down
    // blanks; an open one keeps its line hanging so a nested entry can be traced back up to a folder.
    let gutter = if let Some(rest) = prefix.strip_suffix("└── ") {
        format!("{rest}    ")
    } else if let Some(rest) = prefix.strip_suffix("├── ") {
        format!("{rest}│   ")
    } else {
        prefix.to_string() // the root has no connector to replace
    };
    let last = entry.children.len().saturating_sub(1);
    for (index, child) in entry.children.iter().enumerate() {
        let connector = if index == last {
            "└── "
        } else {
            "├── "
        };
        row_lines(child, &format!("{gutter}{connector}"), lines);
    }
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        CacheAction, Cli, Command, CopyReport, MkdirReport, MoveReport, Ran, RenameReport,
        SearchReport, ShareEntry, ShareInfo, clear_text, copy_text, diff_line, listing_text,
        mkdir_text, move_text, ran_for, rename_text, row_lines, search_live_text, search_read_text,
        share_text,
    };
    use super::{mismatch_note, put_text, report_text};
    use clap::Parser as _;
    use terabox_core::digest::Md5Provenance;
    use terabox_core::ops::{CopyItem, Kind, MoveItem, PutReport, Report};
    use terabox_core::transfer;
    use terabox_core::upload;

    fn get_outcome(provenance: Option<Md5Provenance>, matched: Option<bool>) -> transfer::Outcome {
        transfer::Outcome {
            target: "/x/a.jpg".into(),
            bytes: 100,
            disposition: transfer::Disposition::Downloaded,
            resumed_from: 0,
            md5: Some("content".into()),
            md5_expected: Some("recorded".into()),
            md5_matched: matched,
            md5_provenance: provenance,
        }
    }

    fn put_outcome(provenance: Option<Md5Provenance>, matched: Option<bool>) -> upload::Outcome {
        upload::Outcome {
            target: "/x/a.jpg".into(),
            renamed: false,
            local: "a.jpg".into(),
            bytes: 100,
            route: upload::Route::Chunked,
            resumed_blocks: 0,
            md5_expected: Some("content".into()),
            md5: Some("recorded".into()),
            md5_matched: matched,
            md5_provenance: provenance,
            stored_size: Some(100),
            fs_id: Some(1),
        }
    }

    fn get_report(kind: Kind, files: Vec<transfer::Outcome>) -> Report {
        Report {
            path: "/x".into(),
            kind,
            files,
            failures: vec![],
            notices: vec![],
        }
    }

    fn put_report(kind: Kind, files: Vec<upload::Outcome>) -> PutReport {
        PutReport {
            dir: "/x".into(),
            kind,
            files,
            skipped: vec![],
            failures: vec![],
        }
    }

    #[test]
    fn a_get_mismatch_names_the_block_list_record() {
        let report = get_report(
            Kind::File,
            vec![get_outcome(Some(Md5Provenance::BlockList), Some(false))],
        );
        let text = report_text(&report, std::time::Duration::from_secs(1));
        assert!(
            text.contains("block-list digest, not the content hash"),
            "{text}"
        );
        assert!(text.contains("complete, not truncated"), "{text}");
    }

    #[test]
    fn a_get_mismatch_with_no_form_keeps_the_honest_note() {
        let report = get_report(
            Kind::File,
            vec![get_outcome(Some(Md5Provenance::Unknown), Some(false))],
        );
        let text = report_text(&report, std::time::Duration::from_secs(1));
        assert!(
            text.contains("does not describe the bytes served"),
            "{text}"
        );
        assert!(!text.contains("block-list digest"), "{text}");
    }

    #[test]
    fn a_get_folder_note_counts_each_form() {
        let report = get_report(
            Kind::Folder,
            vec![
                get_outcome(Some(Md5Provenance::BlockList), Some(false)),
                get_outcome(Some(Md5Provenance::BlockList), Some(false)),
                get_outcome(Some(Md5Provenance::Unknown), Some(false)),
                get_outcome(Some(Md5Provenance::Content), Some(true)),
            ],
        );
        let text = report_text(&report, std::time::Duration::from_secs(1));
        assert!(
            text.contains("2 carry the chunked upload's block-list record"),
            "{text}"
        );
        assert!(
            text.contains("1 hash differently with no recognized form"),
            "{text}"
        );
    }

    #[test]
    fn a_put_mismatch_names_the_expected_block_list_record() {
        let report = put_report(
            Kind::File,
            vec![put_outcome(Some(Md5Provenance::BlockList), Some(false))],
        );
        let text = put_text(&report, std::time::Duration::from_secs(1));
        assert!(
            text.contains("exactly the block-list digest of the blocks we sent"),
            "{text}"
        );
        assert!(!text.contains("stored form"), "{text}");
    }

    #[test]
    fn a_put_mismatch_with_no_form_keeps_the_honest_note() {
        let report = put_report(
            Kind::File,
            vec![put_outcome(Some(Md5Provenance::Unknown), Some(false))],
        );
        let text = put_text(&report, std::time::Duration::from_secs(1));
        assert!(
            text.contains("does not describe the bytes served"),
            "{text}"
        );
        assert!(!text.contains("stored form"), "{text}");
    }

    #[test]
    fn no_mismatch_means_no_note() {
        assert_eq!(
            mismatch_note(
                vec![(false, Some(Md5Provenance::Content))].into_iter(),
                "downloads",
                "truncated",
            ),
            None
        );
    }
    fn dir(name: &str) -> ShareEntry {
        ShareEntry {
            name: name.to_string(),
            path: format!("/{name}"),
            is_dir: true,
            mtime: Some(0),
            ..Default::default()
        }
    }

    fn file(name: &str, size: u64) -> ShareEntry {
        ShareEntry {
            name: name.to_string(),
            path: format!("/{name}"),
            size: Some(size),
            mtime: Some(0),
            ..Default::default()
        }
    }

    fn share(title: Option<&str>, file_count: Option<u64>, entries: Vec<ShareEntry>) -> ShareInfo {
        let tally = ShareEntry::tally_slice(&entries);
        ShareInfo {
            code: "1abc".to_string(),
            title: title.map(str::to_string),
            file_count,
            total_bytes: tally.total_bytes,
            files_seen: tally.files,
            folders_seen: tally.folders,
            complete: tally.complete,
            created_at: None,
            expires_at: None,
            entries,
        }
    }

    /// The listing rows of a report, i.e. everything after the header and expiry lines.
    fn body(info: ShareInfo) -> Vec<String> {
        share_text(&info)
            .lines()
            .skip_while(|line| !line.is_empty())
            .skip(1)
            .map(str::to_string)
            .collect()
    }

    fn one_row(entry: &ShareEntry) -> String {
        let mut lines = Vec::new();
        row_lines(entry, "", &mut lines);
        assert_eq!(
            lines.len(),
            1,
            "an annotation must not become a row of its own"
        );
        lines.into_iter().next().expect("one row")
    }

    #[test]
    fn a_skipped_folder_is_annotated_in_place() {
        let mut entry = dir("photos");
        entry.unexpanded = true;
        assert!(one_row(&entry).ends_with("(not listed)"));
    }

    #[test]
    fn a_capped_folder_shows_an_ellipsis() {
        let mut entry = dir("videos");
        entry.truncated = true;
        assert!(one_row(&entry).ends_with("… more"));
    }

    #[test]
    fn a_plain_folder_carries_no_note() {
        let row = one_row(&dir("photos"));
        assert!(!row.contains('(') && !row.contains('…'), "got {row:?}");
    }

    // `cargo test` gives a non-terminal stdout, which is exactly the case the gate exists for.
    #[test]
    fn no_escape_codes_when_piped() {
        let mut entry = dir("photos");
        entry.unexpanded = true;
        assert!(!one_row(&entry).contains('\x1b'));
    }

    #[test]
    fn a_nested_preview_is_drawn_inside_the_name_column() {
        let mut shots = dir("shots");
        shots.children = vec![file("frame.png", 3)];
        let mut photos = dir("photos");
        photos.children = vec![file("vacation.jpg", 1 << 30), shots];

        assert_eq!(
            body(share(
                Some("holidays"),
                Some(2),
                vec![photos, file("notes.txt", 4_300)]
            )),
            [
                "         d  1970-01-01 00:00  photos/",
                "   1.0 GiB  1970-01-01 00:00  ├── vacation.jpg",
                "         d  1970-01-01 00:00  └── shots/",
                "       3 B  1970-01-01 00:00      └── frame.png",
                "   4.2 KiB  1970-01-01 00:00  notes.txt",
            ]
        );
    }

    // The whole point of moving the indent into the name column: nesting must not shunt the numbers.
    #[test]
    fn every_depth_shares_one_name_column() {
        let mut parent = dir("photos");
        parent.children = vec![file("deep.jpg", 1 << 30)];
        let rows = body(share(
            None,
            None,
            vec![parent, file("shallow.jpg", 1 << 30)],
        ));
        // Columns occupy 10 + 2 + 16 + 2 characters, so the name column — and therefore the tree —
        // starts at 30 on a root row and on a nested one alike.
        assert_eq!(rows[0].find("photos/"), Some(30), "got {:?}", rows);
        assert_eq!(rows[1].find("└── deep.jpg"), Some(30), "got {:?}", rows[1]);
        assert_eq!(rows[2].find("shallow.jpg"), Some(30), "got {:?}", rows[2]);
        // The size column's right edge is index 9 on a directory row and on a nested file row alike:
        // indentation moved into the name, not in front of the numbers.
        assert!(rows[0].starts_with("         d  "), "got {:?}", rows[0]);
        assert!(rows[1].starts_with("   1.0 GiB  "), "got {:?}", rows[1]);
    }

    #[test]
    fn an_unknown_date_still_pads_the_column() {
        let mut entry = file("clip.mp4", 1 << 20);
        entry.mtime = None;
        let row = one_row(&entry);
        assert_eq!(row.find("clip.mp4"), Some(30), "got {row:?}");
    }

    #[test]
    fn a_titled_share_keeps_its_count_and_drops_the_word_share() {
        assert_eq!(
            share_text(&share(Some("holidays"), Some(3), vec![file("a.jpg", 1)]))
                .lines()
                .next(),
            Some("holidays (3 top-level item(s))")
        );
    }

    // What the site shows for a share it has no title for — and the reason a bare `share` line went
    // away: it identified nothing.
    #[test]
    fn an_untitled_share_is_named_by_its_first_entry() {
        let info = share(None, Some(6), vec![dir("photos"), file("a.jpg", 1)]);
        assert_eq!(share_text(&info).lines().next(), Some("photos + 5 more"));
        let single = share(None, Some(1), vec![dir("photos")]);
        assert_eq!(share_text(&single).lines().next(), Some("photos"));
    }

    #[test]
    fn a_share_with_no_title_and_nothing_listed_has_no_header() {
        let report = share_text(&share(None, Some(0), vec![]));
        assert_eq!(report.lines().next(), Some("expires: not set"));
    }

    /// The filemanager commands take their arguments positionally, in the order the design names
    /// them; pinning the parse means a reordered field cannot silently swap a name for a folder.
    /// The global flags ride along because a script reaches for `--json` on these like any other.
    #[test]
    fn the_filemanager_commands_parse_their_arguments_in_order() {
        let cli = Cli::try_parse_from(["terabox", "mkdir", "/Media/new"]).expect("mkdir parses");
        assert!(matches!(cli.command, Command::Mkdir { path } if path == "/Media/new"));
        let cli = Cli::try_parse_from(["terabox", "rename", "/a", "b"]).expect("rename parses");
        assert!(
            matches!(cli.command, Command::Rename { path, newname } if path == "/a" && newname == "b")
        );
        let cli =
            Cli::try_parse_from(["terabox", "--json", "mv", "/a", "/Media"]).expect("mv parses");
        assert!(cli.json);
        assert!(matches!(cli.command, Command::Mv { args } if args == vec!["/a", "/Media"]));
    }

    /// `move` is the same command as `mv`, not a second one: the alias is what a user coming from
    /// coreutils types, and it must reach the same dispatch.
    #[test]
    fn move_is_an_alias_of_mv() {
        let cli =
            Cli::try_parse_from(["terabox", "move", "/a", "/b", "/Media"]).expect("alias parses");
        assert!(matches!(cli.command, Command::Mv { args } if args == vec!["/a", "/b", "/Media"]));
        assert!(Cli::try_parse_from(["terabox", "mv", "/only-one"]).is_err());
    }

    #[test]
    fn cp_and_copy_alias_parse_single_and_multi_source() {
        let cli = Cli::try_parse_from(["terabox", "cp", "/a", "/b", "/Media"]).expect("cp parses");
        assert!(matches!(cli.command, Command::Cp { args } if args == vec!["/a", "/b", "/Media"]));
        let cli = Cli::try_parse_from(["terabox", "--json", "copy", "/a", "/a-copy"])
            .expect("copy alias parses");
        assert!(cli.json);
        assert!(matches!(cli.command, Command::Cp { args } if args == vec!["/a", "/a-copy"]));
        assert!(Cli::try_parse_from(["terabox", "cp", "/only-one"]).is_err());
    }

    /// One line each, naming what the drive accepted: the created path, and both ends of a rename
    /// or move — the old name is what was typed, the new one is what every later command must use.
    #[test]
    fn the_filemanager_reports_read_as_one_line_each() {
        assert_eq!(
            mkdir_text(&MkdirReport {
                created: "/Media/new".to_string(),
            }),
            "created /Media/new"
        );
        assert_eq!(
            rename_text(&RenameReport {
                from: "/a".to_string(),
                to: "/b".to_string(),
            }),
            "renamed /a → /b"
        );
        assert_eq!(
            move_text(&MoveReport {
                moved: vec![
                    MoveItem {
                        from: "/a".to_string(),
                        to: "/Media/a".to_string(),
                    },
                    MoveItem {
                        from: "/b".to_string(),
                        to: "/Media/b".to_string(),
                    },
                ],
            }),
            "moved /a → /Media/a\nmoved /b → /Media/b"
        );
        assert_eq!(
            copy_text(&CopyReport {
                copied: vec![
                    CopyItem {
                        from: "/a".to_string(),
                        to: "/Media/a".to_string(),
                    },
                    CopyItem {
                        from: "/b".to_string(),
                        to: "/Media/b".to_string(),
                    },
                ],
            }),
            "copied /a → /Media/a\ncopied /b → /Media/b"
        );
    }

    /// A search match as the drive reports it: the same `Entry` type `ls` renders, with a
    /// known date so the row's columns are pinnable.
    fn found(name: &str, is_dir: bool, size: u64) -> terabox_core::ops::Entry {
        terabox_core::ops::Entry {
            name: name.to_string(),
            path: format!("/Media/{name}"),
            is_dir,
            size,
            mtime: Some(0),
            thumb: None,
            preview: None,
            md5: None,
            fs_id: None,
        }
    }

    /// A read the cache had no part in: the live answer alone, which is every pre-cache test's
    /// baseline.
    fn live_side() -> terabox_core::cache::CacheSide {
        terabox_core::cache::CacheSide::live_only()
    }

    fn block(
        names: &[&str],
        folders: usize,
        age_secs: u64,
        holes: Option<usize>,
    ) -> terabox_core::cache::CachedBlock {
        terabox_core::cache::CachedBlock {
            entries: names.iter().map(|n| found(n, false, 4)).collect(),
            folders,
            age_secs,
            holes,
            complete: holes.map(|h| h == 0),
            truncated: false,
        }
    }

    /// The exit class is where this feature's honesty is finally judged: a refusal the cache
    /// answered is an answer (`0`), a walk the server stopped with rows in hand stays short (`9`),
    /// and a refusal that left nothing to show is the error's own `10` — which never reaches
    /// `ran_for` at all.
    #[test]
    fn a_refusal_the_cache_answered_is_a_finished_command() {
        let read = terabox_core::cache::SearchRead {
            report: SearchReport {
                entries: vec![],
                truncated: false,
                reason: None,
                seen: 0,
                pages: 0,
                stopped_by: None,
            },
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["a.jpg"], 3, 900, Some(1))),
                diff: None,
                asked: true,
                refusal: Some("api/search is rate-limited (errno 31034); waited 7s".to_string()),
            },
        };
        assert!(
            matches!(ran_for(&read.report, &read.cache), Ran::Clean),
            "the user got an answer, labelled with its age and the refusal"
        );
        // The same refusal with nothing in hand stays a failure: no rows, no claim to make.
        let empty = terabox_core::cache::CacheSide {
            cached: None,
            diff: None,
            asked: true,
            refusal: None,
        };
        let short = SearchReport {
            entries: vec![found("a.jpg", false, 4)],
            truncated: true,
            reason: Some("rate-limited"),
            seen: 100,
            pages: 4,
            stopped_by: Some("api/search is rate-limited".to_string()),
        };
        assert!(
            matches!(ran_for(&short, &empty), Ran::Partial),
            "rows the walk paid for and lost the rest of is still `9`"
        );
    }

    /// The served rows and the live rows are two blocks in the human face too, and each says where
    /// it came from. A reader who sees only the first line must still know which is the drive.
    #[test]
    fn a_cached_listing_prints_its_own_block_then_the_drives() {
        let read = terabox_core::cache::ListingRead {
            path: "/Media".to_string(),
            entries: vec![found("new.bin", false, 4), found("kept.bin", false, 4)],
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["kept.bin", "gone.bin"], 1, 1_320, None)),
                diff: Some(terabox_core::cache::Diff { added: 1, gone: 1 }),
                asked: true,
                refusal: None,
            },
        };
        let text = listing_text(&read);
        let head = text.lines().next().expect("a head line");
        assert!(
            head.contains("from cache"),
            "the first block names its source: {head:?}"
        );
        assert!(head.contains("22m"), "and its age: {head:?}");
        assert!(
            text.contains("the drive's own answer"),
            "the live rows are introduced as the drive's, not the cache's:\n{text}"
        );
        assert!(
            text.contains("+1 matched that the cache did not have · 1 cached rows no longer match"),
            "the comparison is its own line:\n{text}"
        );
    }

    /// The no-ask tier is the one place this feature does not ask, so it says so out loud rather
    /// than leaving a cached folder to look like a fetched one.
    #[test]
    fn a_listing_under_ten_minutes_says_nothing_was_asked() {
        let read = terabox_core::cache::ListingRead {
            path: "/Media".to_string(),
            entries: vec![],
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["a.jpg"], 1, 60, None)),
                diff: None,
                asked: false,
                refusal: None,
            },
        };
        let text = listing_text(&read);
        assert!(text.contains("nothing was asked"), "{text}");
        assert!(text.contains("--live"), "and the way past it: {text}");
        assert!(
            !text.contains("the drive's own answer"),
            "no ask, so no claim that one arrived:\n{text}"
        );
    }

    /// Under a refusal the cached rows are the whole answer, and the walk's own "no matches" line
    /// must not appear: it would claim an absence the walk never got to verify.
    #[test]
    fn a_refused_walk_adds_no_absence_claim_to_a_cached_answer() {
        let read = terabox_core::cache::SearchRead {
            report: SearchReport {
                entries: vec![],
                truncated: false,
                reason: None,
                seen: 0,
                pages: 0,
                stopped_by: None,
            },
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["a.jpg"], 3, 900, Some(1))),
                diff: None,
                asked: true,
                refusal: Some("api/search is rate-limited (errno 31034); waited 7s".to_string()),
            },
        };
        let text = search_read_text("a", "/", true, false, &read);
        assert!(text.contains("the live ask was refused"), "{text}");
        assert!(
            !text.contains("no matches"),
            "an unverified absence: {text:?}"
        );
        assert!(
            text.contains("cached folders"),
            "coverage named with the rows, never implied:\n{text}"
        );
    }

    /// A derivation is a picture of some folders, and the only honest way to show it is to say how
    /// many were read and how many were never listed.
    #[test]
    fn a_derivation_names_the_scope_it_actually_saw() {
        let read = terabox_core::cache::SearchRead {
            report: SearchReport {
                entries: vec![found("late.jpg", false, 4)],
                truncated: false,
                reason: None,
                seen: 1,
                pages: 1,
                stopped_by: None,
            },
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["a.jpg"], 12, 400, Some(3))),
                diff: Some(terabox_core::cache::Diff { added: 1, gone: 0 }),
                asked: true,
                refusal: None,
            },
        };
        let text = search_read_text("a", "/Media", true, false, &read);
        assert!(text.contains("from 12 cached folders"), "{text}");
        assert!(
            text.contains("3 of them were never listed"),
            "a partial scope is labelled partial:\n{text}"
        );
        assert!(
            !text.contains("the whole drive"),
            "the cache never claims the drive's extent:\n{text}"
        );
    }

    /// An identical live answer is a fact worth one line, not silence: the user has to learn the
    /// ask happened and changed nothing.
    #[test]
    fn an_unchanged_live_answer_says_so() {
        assert_eq!(
            diff_line(&terabox_core::cache::Diff { added: 0, gone: 0 }),
            "the live answer matches the cache"
        );
    }

    /// `cache clear [NAME]` reports counts by account and never the paths it dropped: the drive
    /// names are the private half of the store, and this line is written to a terminal a user may
    /// paste into a report.
    #[test]
    fn a_clear_reports_accounts_and_no_paths() {
        let cleared = terabox_core::cache::Cleared {
            accounts: vec![("work".to_string(), 3), ("media".to_string(), 1)],
            listings: 4,
            entries: 612,
            bytes: 140_000,
        };
        let text = clear_text(&cleared);
        assert!(text.contains("work: 3 listing(s)"), "{text}");
        assert!(text.contains("media: 1 listing(s)"), "{text}");
        assert!(!text.contains('/'), "no drive path in the report: {text:?}");
        assert_eq!(clear_text(&Default::default()), "the cache held nothing");
    }

    /// `--json` keeps the two answers apart and the live one authoritative, and says which tier the
    /// command ran in: a caller that reads only `entries` must be able to tell an empty folder from
    /// a folder that was never asked about.
    #[test]
    fn the_machine_face_keeps_the_live_answer_authoritative() {
        let read = terabox_core::cache::ListingRead {
            path: "/Media".to_string(),
            entries: vec![found("live.bin", false, 4)],
            cache: terabox_core::cache::CacheSide {
                cached: Some(block(&["cached.bin"], 1, 1_320, None)),
                diff: Some(terabox_core::cache::Diff { added: 1, gone: 1 }),
                asked: true,
                refusal: None,
            },
        };
        let value = serde_json::to_value(&read).expect("serializes");
        assert_eq!(
            value["entries"][0]["name"], "live.bin",
            "entries is the live answer"
        );
        assert_eq!(value["cached"]["entries"][0]["name"], "cached.bin");
        assert_eq!(value["cached"]["age_secs"], 1_320);
        assert_eq!(value["cached"]["folders"], 1);
        assert_eq!(value["diff"]["added"], 1);
        assert_eq!(value["diff"]["gone"], 1);
        assert_eq!(value["asked"], true);
        assert!(value["refusal"].is_null(), "nothing was refused");
        // A per-row source field would make provenance a property of the row; it is a property of
        // the ask, so it lives beside the lists and not inside them.
        assert!(value["entries"][0].get("source").is_none());
        assert!(value["cached"]["entries"][0].get("source").is_none());
    }

    /// `--live` is the opt-out on both commands, and a flag that parses but is ignored is worse
    /// than no flag at all.
    #[test]
    fn live_parses_on_both_reading_commands() {
        let cli = Cli::try_parse_from(["terabox", "ls", "/Media", "--live"]).expect("ls --live");
        assert!(matches!(cli.command, Command::Ls { live: true, .. }));
        let cli = Cli::try_parse_from(["terabox", "ls", "/Media"]).expect("ls");
        assert!(matches!(cli.command, Command::Ls { live: false, .. }));
        let cli = Cli::try_parse_from(["terabox", "search", "a", "--live"]).expect("search --live");
        assert!(matches!(cli.command, Command::Search { live: true, .. }));
        let cli = Cli::try_parse_from(["terabox", "cache", "clear", "work"]).expect("cache clear");
        assert!(matches!(
            cli.command,
            Command::Cache { action: CacheAction::Clear { name: Some(n) } } if n == "work"
        ));
        let cli = Cli::try_parse_from(["terabox", "cache", "clear"]).expect("cache clear all");
        assert!(matches!(
            cli.command,
            Command::Cache {
                action: CacheAction::Clear { name: None }
            }
        ));
    }

    /// `search` takes its key positionally and its scope as long flags; pinning the parse
    /// means a reordered field cannot silently swap the key for the folder. The defaults
    /// follow `ls`: the whole drive, recursive, 200 matches.
    #[test]
    fn the_search_command_parses_its_key_and_scope() {
        let cli = Cli::try_parse_from(["terabox", "search", "vacation"]).expect("search parses");
        assert!(matches!(
            cli.command,
            Command::Search { key, dir, no_recursion, folders_only, limit, live: _ }
                if key == "vacation" && dir == "/" && !no_recursion && !folders_only && limit == 200
        ));
        let cli = Cli::try_parse_from([
            "terabox",
            "--json",
            "search",
            "clip",
            "--dir",
            "/Media",
            "--no-recursion",
            "--folders-only",
            "--limit",
            "5",
        ])
        .expect("scoped search parses");
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Command::Search { key, dir, no_recursion, folders_only, limit, live: _ }
                if key == "clip" && dir == "/Media" && no_recursion && folders_only && limit == 5
        ));
        // The key is the question; without one there is nothing to ask.
        assert!(Cli::try_parse_from(["terabox", "search"]).is_err());
    }

    /// A complete answer: the key and scope lead, the rows carry each match's full path,
    /// and nothing suggests a cap — because none was hit.
    #[test]
    fn a_complete_search_names_its_key_and_scope() {
        let report = SearchReport {
            entries: vec![found("shots", true, 0), found("clip.mp4", false, 1 << 20)],
            truncated: false,
            reason: None,
            seen: 2,
            pages: 1,
            stopped_by: None,
        };
        assert_eq!(
            search_live_text("clip", "/Media", true, false, &report),
            "search \"clip\" under /Media (recursive)\n         d  1970-01-01 00:00  /Media/shots/\n   1.0 MiB  1970-01-01 00:00  /Media/clip.mp4"
        );
    }

    /// A single-folder search says so in its header rather than implying a walk it did not
    /// make — and its rows still carry the full path: one format for every search answer,
    /// so a script's eye (or a human's) never has to guess which scope a row came from.
    #[test]
    fn a_single_folder_search_names_its_scope_and_paths() {
        let report = SearchReport {
            entries: vec![found("clip.mp4", false, 4_300)],
            truncated: false,
            reason: None,
            seen: 1,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("clip", "/Media", false, false, &report);
        assert!(
            text.starts_with("search \"clip\" in /Media (this folder only)\n"),
            "got {text:?}"
        );
        assert!(text.contains("/Media/clip.mp4"), "got {text:?}");
    }

    #[test]
    fn an_empty_search_says_no_matches() {
        let report = SearchReport {
            entries: vec![],
            truncated: false,
            reason: None,
            seen: 0,
            pages: 1,
            stopped_by: None,
        };
        assert_eq!(
            search_live_text("nothing", "/", true, false, &report),
            "search \"nothing\" under / (recursive)\nno matches"
        );
    }

    /// The caller's cap stopped the walk: the note must leave the door open ("may remain")
    /// and name the knob that widens it, under the rows it capped.
    #[test]
    fn a_limit_capped_search_says_more_may_remain() {
        let report = SearchReport {
            entries: vec![found("a.jpg", false, 1)],
            truncated: true,
            reason: Some("limit"),
            seen: 5,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("a", "/", true, false, &report);
        assert_eq!(text.lines().count(), 3, "header, row, note: got {text:?}");
        let note = text.lines().last().expect("a note");
        assert!(note.contains("more matches may remain"), "got {note:?}");
        assert!(note.contains("--limit"), "got {note:?}");
    }

    /// The request budget stopped the walk with the server still holding more: the note
    /// names the budget, and must not point at --limit — raising it cannot help this bound.
    #[test]
    fn a_page_capped_search_names_the_request_budget() {
        let report = SearchReport {
            entries: vec![found("a.jpg", false, 1)],
            truncated: true,
            reason: Some("page-cap"),
            seen: 3000,
            pages: 30,
            stopped_by: None,
        };
        let text = search_live_text("a", "/", true, false, &report);
        assert_eq!(text.lines().count(), 3, "header, row, note: got {text:?}");
        let note = text.lines().last().expect("a note");
        assert!(note.contains("request budget"), "got {note:?}");
        assert!(note.contains("3000 matches asked"), "got {note:?}");
        assert!(note.contains("30 pages of 100"), "got {note:?}");
        assert!(!note.contains("--limit"), "got {note:?}");
    }

    /// Which exit class a search answer belongs to. A refusal that stopped the walk mid-way is a
    /// finished command that came back short — `9`, the class a pull that lost files already lives
    /// in — while every other bound (the caller's cap, the page budget, a complete answer) stays
    /// `0`: the walk asked what it was told to ask and reported what it found. Named as a function
    /// because the distinction is a contract with scripts, and a contract nothing tests is a
    /// contract that drifts — and because measuring it from a shell needs a live throttled account.
    #[test]
    fn a_search_the_server_stopped_short_exits_finished_but_short() {
        let stopped = SearchReport {
            entries: vec![],
            truncated: true,
            reason: Some("rate-limited"),
            seen: 1500,
            pages: 16,
            stopped_by: Some(
                "api/search is rate-limited (errno 31034); waited 7s and retried".to_string(),
            ),
        };
        assert!(
            matches!(ran_for(&stopped, &live_side()), Ran::Partial),
            "a refusal is not a bound the caller set"
        );

        // The bounds a caller sets for itself stay clean: `0` means the walk did what was asked,
        // and a `9` for those would make every capped script run look like a failure.
        for reason in [Some("limit"), Some("page-cap"), None] {
            let report = SearchReport {
                entries: vec![found("shots", true, 0)],
                truncated: reason.is_some(),
                reason,
                seen: 100,
                pages: 30,
                stopped_by: None,
            };
            assert!(
                matches!(ran_for(&report, &live_side()), Ran::Clean),
                "reason {reason:?} is the caller's own bound, not the server refusing"
            );
        }
    }

    /// A refusal that stopped the walk is not a bound the caller set: the rows it paid for are
    /// shown, the stop names the page it reached and the seconds it waited, and nothing suggests
    /// raising --limit. The measured window comes from core's own hint constant, so the figure
    /// cannot be re-worded here.
    #[test]
    fn a_walk_stopped_by_a_throttle_shows_the_pages_it_kept() {
        let report = SearchReport {
            entries: vec![found("shots", true, 0)],
            truncated: true,
            reason: Some("rate-limited"),
            seen: 100,
            pages: 14,
            stopped_by: Some(
                "api/search is rate-limited (errno 31034); waited 7s and retried".to_string(),
            ),
        };
        let text = search_live_text("yujin", "/", true, true, &report);
        assert!(
            text.contains("shots/"),
            "the kept rows are the answer: {text:?}"
        );
        let note = text.lines().last().expect("the hint line");
        assert_eq!(note.trim(), terabox_core::error::RATE_LIMIT_HINT);
        assert!(
            note.contains("~60s"),
            "the measured figure is the advice: {note:?}"
        );
        let stop = text
            .lines()
            .find(|line| line.contains("stopped at page"))
            .expect("the stop line");
        assert!(stop.contains("14 of 30"), "got {stop:?}");
        assert!(stop.contains("31034"), "got {stop:?}");
        assert!(
            !text.contains("--limit to ask"),
            "a refusal is not a cap: {text:?}"
        );
    }

    /// --limit 0 keeps nothing without asking: "no matches" would claim an absence the
    /// walk never verified, so the empty answer says what happened instead.
    #[test]
    fn a_search_that_kept_nothing_never_claims_no_matches() {
        let report = SearchReport {
            entries: vec![],
            truncated: true,
            reason: Some("limit"),
            seen: 0,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("x", "/", true, false, &report);
        assert!(!text.contains("no matches"), "got {text:?}");
        assert!(text.contains("nothing kept"), "got {text:?}");
        assert!(text.contains("--limit"), "got {text:?}");
    }

    /// The header names the folders-only restriction, so a file-less answer reads as "no
    /// folders matched" rather than "nothing matched" — and the unflagged header is unchanged.
    #[test]
    fn a_folders_only_search_names_the_restriction() {
        let report = SearchReport {
            entries: vec![found("shots", true, 0)],
            truncated: false,
            reason: None,
            seen: 1,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("clip", "/Media", true, true, &report);
        assert_eq!(
            text.lines().next().expect("a header"),
            "search \"clip\" under /Media (recursive) (folders only)"
        );
        let plain = search_live_text("clip", "/Media", true, false, &report);
        assert!(!plain.contains("folders only"), "got {plain:?}");
    }

    /// A folders-only walk that asked past matches but kept no folder names the count:
    /// the files were seen, no folder was among them — "no matches" would blame the key
    /// for what was actually a filter over a file-heavy answer.
    #[test]
    fn a_folders_only_search_with_no_folders_names_the_matches_asked() {
        let report = SearchReport {
            entries: vec![],
            truncated: false,
            reason: None,
            seen: 2000,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("yujin", "/", true, true, &report);
        assert!(
            text.contains("no folders among the 2000 matches asked"),
            "got {text:?}"
        );
        assert!(!text.contains("no matches"), "got {text:?}");
    }

    /// An empty answer with matches asked says "nothing kept among the N": the walk saw
    /// entries, so claiming "no matches" would report an absence it never verified.
    #[test]
    fn an_empty_answer_with_matches_asked_says_nothing_kept_not_no_matches() {
        let report = SearchReport {
            entries: vec![],
            truncated: true,
            reason: Some("limit"),
            seen: 7,
            pages: 1,
            stopped_by: None,
        };
        let text = search_live_text("x", "/", true, false, &report);
        assert!(
            text.contains("nothing kept among the 7 matches asked"),
            "got {text:?}"
        );
        assert!(!text.contains("no matches"), "got {text:?}");
    }

    #[test]
    fn parse_preserve_spec_handles_fdupes_inputs() {
        use super::{PreserveChoice, parse_preserve_spec};
        assert_eq!(
            parse_preserve_spec("", 3).unwrap(),
            PreserveChoice::Keep(std::collections::HashSet::from([1]))
        );
        assert_eq!(
            parse_preserve_spec("all", 3).unwrap(),
            PreserveChoice::Keep(std::collections::HashSet::from([1, 2, 3]))
        );
        assert_eq!(parse_preserve_spec("q", 3).unwrap(), PreserveChoice::Quit);
        assert_eq!(
            parse_preserve_spec("1, 3", 3).unwrap(),
            PreserveChoice::Keep(std::collections::HashSet::from([1, 3]))
        );
        assert_eq!(
            parse_preserve_spec("2-3", 4).unwrap(),
            PreserveChoice::Keep(std::collections::HashSet::from([2, 3]))
        );
        assert!(parse_preserve_spec("0", 3).is_err());
        assert!(parse_preserve_spec("4", 3).is_err());
        assert!(parse_preserve_spec("abc", 3).is_err());
    }

    #[test]
    fn share_save_du_and_dupes_commands_parse_and_render() {
        use clap::Parser;

        let cli_save = Cli::try_parse_from([
            "terabox",
            "share",
            "save",
            "https://terabox.com/s/1AbCdEf",
            "--to",
            "/Media",
        ])
        .expect("parse share save");
        assert!(matches!(
            cli_save.command,
            Command::Share {
                action: Some(super::ShareAction::Save { .. }),
                ..
            }
        ));

        let cli_top_save = Cli::try_parse_from([
            "terabox",
            "save",
            "https://terabox.com/s/1AbCdEf",
            "--to",
            "/Media",
        ])
        .expect("parse top-level save");
        assert!(matches!(cli_top_save.command, Command::Save { .. }));

        let cli_share = Cli::try_parse_from(["terabox", "share", "/a", "/b", "--period", "7"])
            .expect("parse share create");
        assert!(matches!(
            cli_share.command,
            Command::Share { action: None, .. }
        ));

        let cli_dupes = Cli::try_parse_from(["terabox", "dupes", "/Photos", "-r", "-d", "-N"])
            .expect("parse dupes");
        assert!(matches!(
            cli_dupes.command,
            Command::Dupes {
                recursive: true,
                delete: true,
                noprompt: true,
                ..
            }
        ));

        let save_report = super::ShareSaveReport {
            link: "https://terabox.com/s/1AbCdEf".to_string(),
            to: "/Media".to_string(),
            kind: terabox_core::ops::Kind::Folder,
            saved: 2,
            skipped: 1,
            folders: 1,
            paths: vec!["/Media/album".to_string()],
        };
        let saved_str = super::share_saved_text(&save_report);
        assert!(saved_str.contains("saved 2 file(s) (1 skipped, 1 subfolder(s)) to /Media"));
        assert!(saved_str.contains("+ /Media/album"));

        let count = super::FolderCount {
            path: "/Photos".to_string(),
            files: 3,
            folders: 1,
            bytes: 2048,
            failures: vec![],
        };
        assert_eq!(
            super::du_text(&count),
            "2.0 KiB (2048 B) across 3 file(s), 1 folder(s) in /Photos"
        );

        let dupes_report = super::DupesReport {
            path: "/Photos".to_string(),
            recursive: true,
            groups: vec![terabox_core::ops::DupeGroup {
                size: 1024,
                files: vec![found("a.jpg", false, 1024), found("a (1).jpg", false, 1024)],
            }],
            duplicate_files: 1,
            wasted_bytes: 1024,
            failures: vec![],
            deleted: None,
        };
        let dupes_str = super::dupes_text(&dupes_report);
        assert!(dupes_str.contains("Set 1 (1.0 KiB each, 2 copies):"));
        assert!(dupes_str.contains("1 duplicate group(s), 1 extra file(s), 1.0 KiB reclaimable"));
    }

    #[test]
    fn share_text_reports_total_size_and_file_count() {
        let mut photos = dir("photos");
        photos.children = vec![file("a.jpg", 1024), file("b.jpg", 2048)];
        let complete = share_text(&share(
            Some("holidays"),
            Some(2),
            vec![photos.clone(), file("readme.txt", 1024)],
        ));
        assert!(
            complete.contains("total: 4.0 KiB (4096 B) across 3 file(s), 1 folder(s)"),
            "got:\n{complete}"
        );

        photos.truncated = true;
        let partial = share_text(&share(Some("holidays"), Some(1), vec![photos]));
        assert!(
            partial.contains("total (preview): 3.0 KiB+ across 2+ file(s), 1+ folder(s) (pass --full for exact total)"),
            "got:\n{partial}"
        );
    }

    #[test]
    fn dry_run_flags_parse_and_render() {
        let cli_get =
            Cli::try_parse_from(["terabox", "get", "/Media", "-r", "--dry-run"]).expect("get");
        assert!(matches!(
            cli_get.command,
            Command::Get {
                recursive: true,
                dry_run: true,
                ..
            }
        ));
        let cli_put =
            Cli::try_parse_from(["terabox", "put", "./notes.md", "--to", "/docs", "--dry-run"])
                .expect("put");
        assert!(matches!(
            cli_put.command,
            Command::Put { dry_run: true, .. }
        ));

        let dl_report = super::DryRunReport {
            direction: super::DryRunDirection::Download,
            source: "/Media".to_string(),
            destination: "/tmp/out".to_string(),
            kind: terabox_core::ops::Kind::Folder,
            items: vec![
                terabox_core::ops::DryRunItem {
                    source: "/Media/a.jpg".to_string(),
                    target: "/tmp/out/a.jpg".to_string(),
                    bytes: Some(1024),
                    action: super::DryRunAction::Transfer,
                    reason: None,
                },
                terabox_core::ops::DryRunItem {
                    source: "/Media/b.jpg".to_string(),
                    target: "/tmp/out/b.jpg".to_string(),
                    bytes: Some(2048),
                    action: super::DryRunAction::Skip,
                    reason: Some("already on disk".to_string()),
                },
            ],
            folders_to_create: vec!["/tmp/out/sub".to_string()],
            transfer_files: 1,
            transfer_bytes: 1024,
            skipped_files: 1,
            skipped_bytes: 2048,
            collisions: 0,
            failures: vec![],
        };
        let dl_text = super::dry_run_text(&dl_report);
        assert!(
            dl_text.contains("dry run (get): /Media → /tmp/out"),
            "{dl_text}"
        );
        assert!(dl_text.contains("mkdir /tmp/out/sub"), "{dl_text}");
        assert!(dl_text.contains("+ a.jpg (1.0 KiB)"), "{dl_text}");
        assert!(
            dl_text.contains("= b.jpg (2.0 KiB) — already on disk"),
            "{dl_text}"
        );
        assert!(
            dl_text.contains(
                "would download 1 file(s) (1.0 KiB), skip 1 (2.0 KiB), create 1 folder(s)"
            ),
            "{dl_text}"
        );

        let ul_report = super::DryRunReport {
            direction: super::DryRunDirection::Upload,
            source: "./notes.md".to_string(),
            destination: "/docs".to_string(),
            kind: terabox_core::ops::Kind::File,
            items: vec![terabox_core::ops::DryRunItem {
                source: "./notes.md".to_string(),
                target: "/docs/notes.md".to_string(),
                bytes: Some(512),
                action: super::DryRunAction::Collision,
                reason: Some("different bytes".to_string()),
            }],
            folders_to_create: vec![],
            transfer_files: 0,
            transfer_bytes: 0,
            skipped_files: 0,
            skipped_bytes: 0,
            collisions: 1,
            failures: vec![],
        };
        let ul_text = super::dry_run_text(&ul_report);
        assert!(
            ul_text.contains("dry run (put): ./notes.md → /docs"),
            "{ul_text}"
        );
        assert!(
            ul_text.contains("! ./notes.md → /docs/notes.md (512 B) — different bytes"),
            "{ul_text}"
        );
        assert!(
            ul_text.contains("would upload 0 file(s) (0 B), skip 0 (0 B), 1 collision(s)"),
            "{ul_text}"
        );
    }

    #[test]
    fn trash_and_share_management_and_concurrency_parse_and_render() {
        let cli_tlist =
            Cli::try_parse_from(["terabox", "trash", "list", "--limit", "50"]).expect("trash list");
        assert!(matches!(
            cli_tlist.command,
            Command::Trash {
                action: super::TrashAction::List { limit: 50 }
            }
        ));

        let cli_trestore =
            Cli::try_parse_from(["terabox", "trash", "restore", "101", "102"]).expect("restore");
        assert!(matches!(
            cli_trestore.command,
            Command::Trash {
                action: super::TrashAction::Restore { fs_ids }
            } if fs_ids == vec![101, 102]
        ));

        let cli_tdel = Cli::try_parse_from(["terabox", "trash", "delete", "101", "--yes"])
            .expect("trash delete");
        assert!(matches!(
            cli_tdel.command,
            Command::Trash {
                action: super::TrashAction::Delete { fs_ids, yes: true }
            } if fs_ids == vec![101]
        ));

        let cli_tclear =
            Cli::try_parse_from(["terabox", "trash", "clear", "--yes"]).expect("trash clear");
        assert!(matches!(
            cli_tclear.command,
            Command::Trash {
                action: super::TrashAction::Clear { yes: true }
            }
        ));

        let cli_slist =
            Cli::try_parse_from(["terabox", "share", "list", "--active", "--limit", "25"])
                .expect("share list");
        assert!(matches!(
            cli_slist.command,
            Command::Share {
                action: Some(super::ShareAction::List {
                    limit: 25,
                    active: true
                }),
                ..
            }
        ));

        let cli_scancel =
            Cli::try_parse_from(["terabox", "share", "cancel", "901", "902", "--yes"])
                .expect("share cancel");
        assert!(matches!(
            cli_scancel.command,
            Command::Share {
                action: Some(super::ShareAction::Cancel { share_ids, yes: true }),
                ..
            } if share_ids == vec![901, 902]
        ));

        let cli_screat =
            Cli::try_parse_from(["terabox", "share", "/a", "/b", "--period", "7"]).expect("share");
        assert!(matches!(
            cli_screat.command,
            Command::Share { action: None, .. }
        ));

        let cli_get_def = Cli::try_parse_from(["terabox", "get", "/a"]).expect("get default");
        assert!(matches!(
            cli_get_def.command,
            Command::Get {
                concurrency: None,
                ..
            }
        ));
        let cli_get_set =
            Cli::try_parse_from(["terabox", "get", "/a", "--concurrency", "8"]).expect("get 8");
        assert!(matches!(
            cli_get_set.command,
            Command::Get {
                concurrency: Some(8),
                ..
            }
        ));
        let cli_put_def = Cli::try_parse_from(["terabox", "put", "./a"]).expect("put default");
        assert!(matches!(
            cli_put_def.command,
            Command::Put {
                concurrency: None,
                ..
            }
        ));

        let tl = super::trash_list_text(&[terabox_core::ops::TrashEntry {
            fs_id: 123456,
            name: "old.bin".to_string(),
            path: "/docs/old.bin".to_string(),
            is_dir: false,
            size: 2048,
            deleted_at: Some(0),
            left_days: Some(29),
            md5: None,
            thumb: None,
            preview: None,
        }]);
        assert!(tl.contains("123456"), "{tl}");
        assert!(tl.contains("/docs/old.bin"), "{tl}");
        assert!(tl.contains("29d left"), "{tl}");

        assert!(
            super::trash_restore_text(&super::TrashRestoreReport {
                restored: vec![123456],
                task_id: Some(7),
            })
            .contains("restored 1 item(s) (task 7)")
        );
        assert!(
            super::trash_delete_text(&super::TrashDeleteReport {
                deleted: vec![123456],
                task_id: None,
            })
            .contains("permanently deleted 1 item(s)")
        );
        assert_eq!(
            super::trash_clear_text(&super::TrashClearReport { task_id: Some(9) }),
            "recycle bin cleared (task 9)"
        );

        let sl = super::share_list_text(
            &super::ShareListReport {
                shares: vec![terabox_core::ops::ShareRecord {
                    share_id: 388362941653,
                    name: "pack".to_string(),
                    link: "https://1024terabox.com/s/1abc".to_string(),
                    password: Some("ab12".to_string()),
                    created_at: Some(0),
                    expired_days: 7,
                    expired_type: 1,
                    expires_at: Some(7 * 86_400),
                    file_count: 3,
                    size: 4096,
                    status: 0,
                    active: true,
                    is_pay_link: false,
                }],
                total: 1,
            },
            false,
        );
        assert!(sl.contains("[388362941653] active  pack"), "{sl}");
        assert!(sl.contains("pwd: ab12"), "{sl}");
        assert!(sl.contains("showing 1 of 1 share(s)"), "{sl}");

        assert!(
            super::share_cancel_text(&super::ShareCancelReport {
                cancelled: vec![388362941653],
            })
            .contains("cancelled 1 share(s)")
        );
    }

    #[test]
    fn batch_get_parses_and_renders() {
        let cli = Cli::try_parse_from([
            "terabox",
            "get",
            "-r",
            "https://1024terabox.com/s/1aaa",
            "https://1024terabox.com/s/1bbb",
            "https://1024terabox.com/s/1ccc",
        ])
        .expect("batch get");
        assert!(matches!(
            cli.command,
            Command::Get {
                ref sources,
                recursive: true,
                ..
            } if sources == &[
                "https://1024terabox.com/s/1aaa",
                "https://1024terabox.com/s/1bbb",
                "https://1024terabox.com/s/1ccc",
            ]
        ));

        let cli_dry = Cli::try_parse_from([
            "terabox",
            "get",
            "/Media/a.jpg",
            "https://1024terabox.com/s/1aaa",
            "--to",
            "/tmp/out",
            "--dry-run",
        ])
        .expect("batch get dry run");
        assert!(matches!(
            cli_dry.command,
            Command::Get {
                ref sources,
                dry_run: true,
                ..
            } if sources == &["/Media/a.jpg", "https://1024terabox.com/s/1aaa"]
        ));

        assert!(Cli::try_parse_from(["terabox", "get"]).is_err());

        let ok_report = get_report(Kind::File, vec![get_outcome(None, None)]);
        let batch_ok = super::BatchGetReport::new(
            2,
            vec![
                super::BatchGetEntry {
                    source: "https://1024terabox.com/s/1aaa".to_string(),
                    elapsed_ms: 500,
                    report: Some(ok_report.clone()),
                    error: None,
                },
                super::BatchGetEntry {
                    source: "https://1024terabox.com/s/1bbb".to_string(),
                    elapsed_ms: 500,
                    report: Some(ok_report.clone()),
                    error: None,
                },
            ],
            false,
        );
        assert!(batch_ok.complete());
        let ok_text = super::batch_report_text(&batch_ok, std::time::Duration::from_secs(1));
        assert!(
            ok_text.contains("[1/2] https://1024terabox.com/s/1aaa"),
            "{ok_text}"
        );
        assert!(
            ok_text.contains("[2/2] https://1024terabox.com/s/1bbb"),
            "{ok_text}"
        );
        assert!(
            ok_text.contains("batch: 2/2 source(s) complete"),
            "{ok_text}"
        );

        let batch_partial = super::BatchGetReport::new(
            2,
            vec![
                super::BatchGetEntry {
                    source: "https://1024terabox.com/s/1aaa".to_string(),
                    elapsed_ms: 500,
                    report: Some(ok_report),
                    error: None,
                },
                super::BatchGetEntry {
                    source: "https://1024terabox.com/s/1bad".to_string(),
                    elapsed_ms: 100,
                    report: None,
                    error: Some("share not found".to_string()),
                },
            ],
            false,
        );
        assert!(!batch_partial.complete());
        let partial_text =
            super::batch_report_text(&batch_partial, std::time::Duration::from_secs(1));
        assert!(partial_text.contains("! share not found"), "{partial_text}");
        assert!(
            partial_text.contains("batch: 1/2 source(s) complete in 1.0s, 1 failed"),
            "{partial_text}"
        );

        let batch_dry = super::BatchDryRunReport::new(
            2,
            vec![super::BatchDryRunEntry {
                source: "/Media".to_string(),
                report: None,
                error: Some("not found".to_string()),
            }],
            true,
        );
        assert!(!batch_dry.complete());
        let dry_text = super::batch_dry_run_text(&batch_dry);
        assert!(
            dry_text.contains("batch dry run: 0/2 source(s) ready, 1 failed, cancelled"),
            "{dry_text}"
        );
    }
}

---
id: terabox-rs-goal-and-requirements
type: goal-and-requirements
status: active
title: terabox-rs — native Rust client for TeraBox
---

# terabox-rs — native Rust client for TeraBox

> Move files in and out of a TeraBox drive from any machine, without the official desktop app.

## Overview

TeraBox's official desktop client is an Electron bundle: ~819 MB installed, a Chromium shell
around file transfers, and a hard dependency on legacy GTK libraries that recent
distributions and NixOS no longer ship, so on those systems the app cannot be installed at all.

terabox-rs is an open-source native Rust client for an existing TeraBox account. It talks to the
drive directly from a CLI, resolves and downloads shared links reliably, and exposes the same
operations as machine-readable JSON and over an MCP server so scripts, daemons, and agents can
drive it. First-build platforms are Linux x86_64 and aarch64; Windows and macOS are supported
targets of the project.

## Problem Statement

Someone with files on a TeraBox drive wants them locally — or wants someone else's shared link in
their own drive. Today they have three paths, each broken in a different way:

- **The official desktop app** does the job on Windows and Debian/Ubuntu, but its dependency chain
  cannot be satisfied on modern distros and NixOS, and it is a full Chromium/Electron GUI even when
  the task is one file copy. There is no headless mode: it cannot live on a VPS or NAS.
- **The website** throttles downloads, gives no resume, and offers no way to automate anything;
  each interrupted or failed file has to be re-triggered by hand in a browser.
- **Ad-hoc scripts against the web API** (cookie + `curl`/`aria2`, link-resolver bots) work, but
  hand the user the failure handling: interrupted downloads are retried manually, and retried
  downloads routinely leave **duplicate copies of the same file** for reasons the user cannot see.

Nothing on that list is small, installable everywhere, scriptable, and *reliable* — a download that
either completes or reports exactly why it did not.

## Target Users

- **Linux power user on a modern distro** (NixOS, Arch, current Debian/Ubuntu) with a personal
  TeraBox account. Wants their files down or a pasted link's contents saved. Cannot install the
  official client and has no patience for it.
- **Self-hoster** running a VPS, home server, or NAS: no display server, no browser, transfers
  launched from a shell or a cron job, often unattended.
- **Automation and agent developer** wiring TeraBox into a bot, a pipeline, or an LLM agent through
  JSON output or MCP, and needing failures to be typed rather than grepped from prose.

## Jobs to Be Done

- When I get a TeraBox link in a chat or a forum, I want to pull the whole thing down in one
  command, so that I have the files before the share expires.
- When a large download dies at 80 %, I want to re-run the same command and have it continue, so
  that I never end up with three half-written copies to sort through.
- When a transfer fails, I want to be told which kind of failure it was, so that I know whether to
  retry, re-authenticate, or give up.
- When I run this on a headless box, I want one login made elsewhere to carry over, so that a
  captcha never blocks an unattended job.
- When I script or agent-drive the tool, I want every human operation available as structured data,
  so that I am not parsing terminal output.
- When I click a TeraBox link in the browser, or open one from the applications menu, I want the
  desktop app to land on that share — not a blank window, and not a second one beside the first — so
  that the thing I clicked is the thing I see.
- When the machine I administer already knows where files should go, I want that declared once for
  the install or per account, so that nobody has to open the app to set a download folder and a
  generation change cannot leave a stale one behind.

## Key User Story

On NixOS, `nix profile install git+https://github.com/AnhNhan/terabox-rs` gives me `terabox`. I paste a
`1gb.tv` link whose share expires in two days. The client warns that the share has an expiry date,
lists the 340 files across four sub-folders, and downloads the tree into `~/Downloads/<share name>`
with the folder structure intact, using parallel range requests on the big files. I kill the laptop
halfway. I boot, run the same command, and it finishes the remaining bytes into the same files.
Then `terabox share save <link> --to /Media` transfers the folder into my own drive.

## Goals

1. **First-try fetch.** Download a file or an entire shared folder from a pasted TeraBox link on
   the first try.
2. **Survive interruption.** A killed, dropped, or power-cut transfer resumes from the bytes already
   on disk — one output file per source file, never a duplicate.
3. **Exit with the reason.** Every failure names itself (expired share, removed link, wrong
   password, auth expired, quota) as a distinct exit code and JSON error.
4. **Run where the official app cannot.** x86_64 and aarch64 Linux including NixOS; headless on a
   VPS or NAS.
5. **Be automatable.** Every operation reachable through `--json` and the MCP server, no stdout
   scraping. Interactive sign-in is the one exception kept CLI-only, so a password never enters an
   agent's transcript (see the MCP capability).
6. **Fetch at the account's own ceiling.** Concurrency where it raises the ceiling. Measured: the
   free tier's limit is **per file, not per connection** — four separate files in a folder each pulled
   ~425 KiB/s at once, while one 106 MB file pulled ~62 KiB/s on a single connection and no better on
   four. So the parallel that pays is files-within-a-folder; splitting one file is available (`--spans`)
   and is off by default. *(Premium behaviour is unmeasured: the tier is reported, and the ceiling is
   not assumed.)*
   A run held far under the rate its own line delivered when it started **says so**, in the same words
   to every face: the gap, what can cap a line above a single connection, and the fact that the
   concurrency the user chose was not the mistake. A number like 100 KiB/s with no explanation reads as
   a broken client, and the honest reading of it belongs to a server the client cannot inspect — so the
   cause is never asserted, only the measurement. A `premium` session hears nothing, because no
   measurement of that tier's ceiling exists to compare against.

## Non-Goals

- **No sync or backup.** No mirroring a local folder to the drive or back, no photo/video watcher.
  One-shot transfers only.
- **No other cloud providers.** 115, Quark, Baidu Pan and friends are out of scope: this is a
  TeraBox client, not a multi-cloud downloader.

## Success Conditions

- A 10 GB file interrupted with SIGKILL three times completes to exactly one correct file on retry.
- A NixOS user goes from clone to a downloaded file in under 5 minutes.
- A script or agent performs link resolve → folder list → download → save-to-drive without parsing
  human text.

## Capabilities

- **Account login.** Credentials (email + password) with the verification challenge TeraBox requires
  (code, captcha). The challenge is answered either in the same run or by a later invocation, so an
  SSH drop or a headless box does not lose the login attempt. Session persisted in the OS keyring
  with a `0600` file fallback. Storing the
  password for automatic session refresh is offered and documented, and defaults to off.
- **Multi-account.** Several accounts in one config as named profiles, one active per command,
  switchable by name: `auth list` shows them, `auth switch <name>` chooses the default, `--account
  <name>` (or `TERABOX_ACCOUNT`) overrides for one command, `auth logout` forgets one or all. A
  command never runs as an account nobody chose — with several registered and none active it says so
  rather than picking one. Each profile carries its own pseudo-device identity, so two accounts never
  present the same device.
- **Browse the drive.** List and search the account's folders and files with sizes, paths, and
  timestamps; large listings are streamed, not buffered. `terabox get <path>` pulls one of them to disk,
  resuming an interrupted transfer from the bytes already written.
- **Upload into the drive.** `terabox put <file|folder>… --to <drive folder>` sends files up: a
  missing destination folder is made with its parents (only the missing ones — the service files a
  timestamped twin when asked to create a folder that exists), `-r` reproduces a local tree, large
  files go up block by block with the drive's own answer deciding which blocks still need sending,
  and a finished file is checked against what the drive lists. Re-running a killed push is the
  normal way to finish it: a name the drive already holds at the same length is skipped as
  delivered and counted, not failed. A name held by different bytes is refused before any byte
  moves; `--force` uploads anyway — the service offers no in-place replace, and the report names
  where the arrival actually went.
- **Manage the drive.** Create folders (missing parents built, an existing name refused rather
  than twinned), rename in place, move or copy server-side (coreutils semantics across single or
  multiple sources), and delete — on every face. Each refusal names itself before anything moves:
  a taken name is refused (the service offers no in-place replace), the root and self-nesting
  moves/copies are guarded, and a move's or copy's destination folder must already exist. Deletes
  stay confirmation-gated on a terminal.
- **See unfinished transfers.** `terabox transfers list` shows every partial on disk with the bytes it
  holds, how long ago the last one arrived, and what re-running would do with it; `transfers
  clean --older-than <dur>` prunes only rows named beforehand.
- **Cached listings, encrypted at rest.** Both faces share one listing store, keyed by
  `(account, path)` — the account half is what stops `auth switch` from painting the previous
  account's drive. Persisting it is **on by default** (the window's toggle turns it off, and off
  deletes the file) and happens only when a keyring is reachable: the store is encrypted
  (AES-256-GCM) under a keyring-held key and its file is `0600`, so a picture of the drive never
  sits on disk in the clear and never sits there world-readable. Every listing a command fetches
  warms the store, including one fetched by a script with no window open.
- **Cache-served answers name their age.** When a folder was listed recently enough, the answer to
  `ls` or `search` arrives without waiting, and when the drive refuses to talk the answer arrives
  anyway: a listing served from the cache, or a search answered by matching the key against the
  listings already on hand, labelled with its age — and, for a search, with the number of cached
  folders it was derived from and the number inside the asked scope that were never listed. A
  picture older than the servable bound is not served at all.
  **The cache is a mirror, not a substitute: it does not save asks.** Every cached answer is
  followed by the live ask, which then overwrites the picture — so nothing here makes the account's
  frequency-control window shorter, cheaper, or less likely. The one exception is stated where it
  bites: a listing younger than the no-ask bound is served without asking, because asking again
  seconds later says nothing new about a folder the user is looking at. Read the capability as
  latency and survivability, not as quota.
- **Resolve and download share links.** Accepts any mirror domain and short link
  (`terabox.com`, `1024terabox.com`, `1gb.tv`, `teraboxlink…`), plus link passwords given on the
  command line. Walks folder shares recursively and paginates past the API's per-request limit,
  preserving tree structure. Several files per folder fetch concurrently; resume keyed to the target
  path. *Live constraint (confirmed):* the server gates every share write — save or direct link —
  to a desktop-client session, and refuses every login a CLI can make
  (`need verify_v2`); the client reports that as its own error kind, and the workaround it hints is
  the app-save + drive-`get` route.
- **Expiry visibility.** When a share carries an expiry date, it is reported prominently up front —
  before any bytes move — with the remaining time.
- **Save-to-drive.** Transfer a shared file or folder into the user's own drive first, then pull
  from there, for the shares that only download that way.
- **Typed failures.** Expired share, removed link, deleted file, wrong password, auth expired,
  quota/size cap: each its own exit code and JSON error object. So is the account's rate limit — and
  because the client waits out a throttle before reporting one, the code means "this refusal outlasted
  the retries", not "one refusal happened". A refusal is a *failure* only when there is nothing to
  show: a command whose own walk was refused with rows in hand, or with a cached answer to serve, has
  answered and exits clean, with the refusal named in its report.
- **JSON on every command.** `--json` structured output as a supported interface, not a debug flag.
- **Sanitized wire transcript.** `--wire-dump` writes redacted request/response pairs, so a real run
  can be filed as a fixture or as the report that TeraBox changed its API — without exposing a
  session, a token, or a password.
- **MCP server.** The same operations exposed over MCP (`terabox mcp serve`, stdio) so agents and
  other programs drive the client directly. Transfers are background jobs the agent polls by id
  (a multi-GB pull outlives a request timeout); sign-in stays a CLI step, so a password never enters
  an agent's transcript — the MCP auth tools manage profiles `terabox auth login` registered.
- **Desktop window.** `terabox-ui` is a native desktop face over the same operation set: browse and
  manage the drive (search, new folder, rename, move), paste and pull share links — protected ones
  included — watch transfers live with cancel, one-click resume of a remembered partial, and open
  of what arrived, and manage accounts in a window. A link opened outside the window — from the
  launcher or a browser — reaches the same Share view the paste box feeds, and it reads the link
  without saving anything: bytes move only when a person says so. It is an
  additional, optional binary for users who want a GUI — the headless CLI stays the primary,
  scriptable deliverable, and the window holds no logic the CLI does not also have.
- **Installable, unattended-friendly artifacts.** `cargo install`, prebuilt binaries for x86_64 and
  aarch64 Linux, Windows, and macOS, and a Nix flake; built and published by GitHub Actions. Each release
  archive carries both faces — the CLI and the desktop window — except the static musl one, which is
  the CLI alone: the headless artifact holds no GUI toolkit, and a fully static binary could not
  load one's libraries anyway. The glibc window archive assumes a Freedesktop-style system, so on
  NixOS and Guix the window comes from the flake, which wraps it with the libraries it loads.
  Installed through the flake on Linux, the window is also a desktop application: a start-menu entry
  that opens share links, with its icon. `programs.terabox` modules for NixOS and home-manager let a
  system declare where downloads go — install-wide and per account — beneath whatever the user's own
  config says.
- **Unofficial status stated.** README and `--version` say the tool is unaffiliated with TeraBox and
  built against its undocumented web API.

## Non-Functional Requirements

- Single static Linux binary for the CLI; no bundled Chromium, no GUI toolkit in the headless
  artifact. Release artifact under 20 MB, under 150 MB RSS during a 10 GB multi-part download. The
  desktop window is a separate, optional binary with its own renderer; it does not change the CLI's
  footprint.
- TLS through `rustls`, so the binary carries no OpenSSL dependency across distributions.
- Folder trees of 10 000+ items listed without loading the whole listing into memory.
- Free and premium accounts both work; the client reports the cap the account is given rather than
  hiding it. *(Behaviour as drafted — you left "circumventing account limits" unlisted rather than
  excluded, so it stays open as a product decision.)*
- **The drive's recorded `md5` is a creation record, not a content digest.** It is the content digest
  for a single-block entry but the digest of the submitted block list for a chunked one, and a share
  save inherits the sharer's record — so a multi-block file's bytes never hash to it, while a
  single-block file's do. The client therefore measures a transfer against its own response (length is
  the verdict) and reports the digests plus the record's recognized form — `--json` and the human note
  show what the drive claimed, what arrived, and whether the claim is the content digest, the chunked
  block-list record, or neither — rather than failing a good transfer over a number that was never
  comparable. A user who needs the stored form exactly should know this tool fetches the served one.
- **Live progress, measured not signalled.** A terminal sees an animated bar with files and bytes
  done, throughput over a recent window and the per-file share of it, the lifetime average, and an ETA
  once the total can no longer grow. Piped output gets one plain line per file and no escape codes, with
  throughput verdicts on stderr so a redirected report stays clean. The transfer commands under `--json`
  get the same events as one JSON object per line on stdout, ending with the report envelope as the last
  line, so a driver learns a run is capped while it is still running; chunk arrivals fold into a
  periodic summary rather than a line each. A `search` the server throttled prints its waits the same
  way — `note` lines, then the envelope — because a run that has started spending seconds is a live
  run. Every other command keeps printing one document.
  *(This replaced "`--json` gets no progress at all": one document per command was the old contract, and
  a capped run under it could report only a low average and its failures. Parsing a pull's stdout as a
  single document no longer works — read the last line.)*
- Session and password material never world-readable: keyring, else `0600` file. The same rule
  covers the listing cache — `0600` when this build creates it, and a file found looser (as the
  previous build left it) repaired on open. Where a platform has no portable file mode, that is
  documented rather than assumed away.

## Technology

| Aspect | Choice | Rationale |
|---|---|---|
| Language | Rust | static single-binary delivery on systems where the official Linux package cannot install |
| License | MIT OR Apache-2.0 | permissive keeps the crate reusable and avoids the dependency restrictions of GPL |
| Async runtime | tokio | concurrent range downloads and MCP server multiplexed in one process |
| HTTP | reqwest + rustls | no OpenSSL to track across distros and cross-compilation targets |
| CLI | clap derive subcommands | one command tree shared by humans and `--json` callers |
| Desktop UI | Dioxus Native (Blitz renderer), pinned `0.8.0-alpha.3` | a native window over the same ops layer, no webview; see the `terabox-ui` module spec for the pin and its vendored fix |
| Secret storage | `keyring` with `0600` file fallback | headless machines have no keyring daemon |
| MCP | `rmcp` (Rust SDK) over stdio | stdio needs no port, no daemon, and composes with agent harnesses |
| Resume state | sidecar `.part` keyed to the target path | the goal "one output file per source file" is enforced by construction |
| Server interface | TeraBox undocumented web API (`app_id=250528`, `/api/list`, `/share/list`, `/share/pset`, `dlink` with UA + cookie headers) — *endpoints to be confirmed against the live server during implementation* | no official public API exists |
| CI | GitHub Actions matrix: x86_64/aarch64 Linux (musl and gnu), Windows, macOS; artifacts published on tag | the four platforms the project commits to |

## Alternatives Considered

- **Official TeraBox desktop client** (distributed as Linux `.deb`/`.rpm` packages) — the incumbent
  being replaced. ~819 MB Electron GUI with legacy GTK dependencies, no CLI, no headless mode.
- **Trauso** — <https://github.com/aruxyz/trauso>. Rust + Tauri v2 with a React front end; a GUI
  share-link downloader. Gap: the GUI is the product — no headless binary, no `--json`, no MCP, no
  drive browsing or save-to-drive.
- **OpenList / Alist Terabox driver** — <https://openlistteam.github.io/docs/guide/drivers/Terabox.html>.
  Mounts a Terabox drive behind a web file manager. Gap: cookie hunting through DevTools for the
  refresh token, server-side traffic through the mount host, and a track record of breaking on API
  changes (jstoken refresh, >1 GB uploads) — a mount, not a client you script.
- **1024TeraboxCLI / its REST API docs** — <https://herobenhero.github.io/1024TeraBox-REST-API/>.
  A REST surface over the same unofficial API.
  Gap: reference docs and a REST surface, not a packaged, resumable transfer tool.
- **saahiyo/terabox-gateway** — <https://github.com/saahiyo/terabox-gateway>. FastAPI link resolver
  deployed on Vercel. Gap: a hosted third-party service that returns links; bytes and failure
  handling stay with the caller.
- **aioterabox** — <https://pypi.org/project/aioterabox/>. Python async client library with
  email/password login and challenge continuation. Gap: a library embedded in someone else's
  Python program, not an end-user or agent tool.
- **anasty17/mirror-leech-telegram-bot** (Terabox support) —
  <https://github.com/anasty17/mirror-leech-telegram-bot>. Cookie-authenticated recursive share crawl
  feeding aria2. Gap: its interface is a Telegram bot on a seedbox, with `teraboxdl.site` as the
  fallback when cookies are missing.
- **No Rust client exists on crates.io** — the closest Rust work (Trauso) is a Tauri GUI, and generic
  downloader crates like `traxex` do not speak the TeraBox API. This is the gap terabox-rs fills.

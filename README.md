# terabox-rs

A native Rust client for [TeraBox](https://www.terabox.com/): resolve and download shared links,
browse your drive, and drive it all from a script or an agent — without the official desktop app.

> **Unofficial — use at your own risk.** Not affiliated with, endorsed by, or sponsored by TeraBox
> or Flextech. Built against TeraBox's undocumented web API; also stated in `terabox --version`.
> Public repository: [github.com/AnhNhan/terabox-rs](https://github.com/AnhNhan/terabox-rs) · See
> [Disclaimer](#disclaimer) below.

## Why

The official Linux client is a ~819 MB Electron bundle that depends on legacy GTK libraries recent
distributions and NixOS no longer ship, has no headless mode, and offers nothing to script.
terabox-rs is one small static binary: `--json` on every command, resumable downloads, typed
failure reasons, and an MCP server.

## Features

**Auth & accounts**
- Credential login with the server's verification challenge — interactive, or resumed on a
  headless box with `--code`. The anti-bot drag puzzle is solved inline, no browser needed.
- Sessions in the OS keyring, with a `0600` file fallback for headless machines.
- Several accounts as named profiles: `auth list` / `switch` / `logout`, and `--account NAME`
  (or `TERABOX_ACCOUNT`) to run one command as another account.

**Transfers**
- `get <path>` — download a file or a whole folder tree (`-r`), streamed to a `.part` and
  resumable across a kill, with a live bar (files/bytes done, throughput, ETA).
- `put <local>… --to <folder>` — upload files and trees; the destination folder is created with
  its parents. Every file travels as blocks, hashed once locally; a killed run leaves a manifest
  and the re-send asks the drive which blocks it still wants.
- `get <share-link>` — resolves the share and downloads **directly** via per-file signed links
  (no save quota spent). If the direct link is gated, it falls back to batching the share into
  your drive, pulling from there, and deleting the copies.
- Resilient: an idle watchdog catches CDN edges that go silent, re-mints the link and retries
  once, resuming where it stopped. Anti-bot puzzles on the way are solved headlessly
  (`--no-solve-captcha` opts out).
- Concurrency defaults to **4** parallel files on free/unknown accounts and **24** on premium
  (`--concurrency N` overrides); runs on one instance share a single transfer slot pool.
- `--dry-run` plans downloads/uploads/skips/collisions without transferring; `transfers list`
  and `transfers clean --older-than 30d` manage what a killed run left behind.

**Drive & shares**
- `ls`, `search` (recursive, `--folders-only`), `du`, `dupes` (exact size+MD5, `-d`/`-N` delete),
  `mkdir`, `rename`/`mv`, `cp` (server-side copy), `del`.
- `share` (create a public link, `--period`/`--password`), `share list`, `share cancel`,
  `save` (a share into your drive), and `link` (read a share without signing in).
- `trash list` / `restore` / `delete` / `clear` for the recycle bin.

**Scripting & agents**
- `--json` on every command; typed exit codes; progress on stderr so `> log` keeps the report.
- An MCP server (`terabox mcp serve`) over stdio JSON-RPC covering the same operations, including
  `trash_*`/`share_*` tools, background transfer jobs (`get`/`put` + `job_status`/`job_cancel`),
  and `--dry-run` planning.
- Shell completions (bash/zsh/fish/powershell/elvish) and a sanitized `--wire-dump` transcript
  for filing API drift.

**Desktop window** — `terabox-ui`, an optional second binary on Dioxus Native (Blitz): browse the
drive, restore from **Trash**, manage **Shares**, watch **Transfers** live, and switch accounts.
The headless CLI remains the primary, scriptable deliverable.

## Status

Alpha. The auth spine, drive listing/search, share resolution, and resumable up/download all work
end to end against the live service. The API is undocumented and may drift; failures are reported
as typed reasons rather than guesses. See `architecture.md` for the wire contract and
`goal-and-requirements.md` for the product goals.

## Install

### Prebuilt binaries

Tagged releases ship prebuilt binaries on the
[GitHub releases page](https://github.com/AnhNhan/terabox-rs/releases), next to a `SHA256SUMS.txt`:

- **Linux x86_64** — glibc tarball, `.deb`, `.rpm`, plus a static musl build.
- **Linux aarch64** — glibc tarball, `.deb`, `.rpm`.
- **Windows x86_64** — zip.
- **macOS universal** (x86_64 + aarch64) — tarball.

Each archive and Linux package carries both faces: the `terabox` CLI and the `terabox-ui` window
(the `.deb`/`.rpm` also install the desktop entry and icon). The static musl archive is the
exception and ships the CLI alone — a fully static binary cannot load the libraries the window
needs at runtime.

The Linux **glibc** window assumes a Freedesktop-style system: `terabox` is fully self-contained,
but `terabox-ui` links `libfontconfig` and loads wayland, X11, xkbcommon and the Vulkan loader at
runtime. On NixOS or Guix those are not where an ordinary distro puts them, and the downloaded
binary stops before it starts (`error while loading shared libraries: libfontconfig.so.1`) —
install the window from the flake instead, which wraps it with exactly that library set.

### Nix

With Nix (Linux and macOS), the flake builds the same release binary — tests included:

```sh
nix profile install git+https://github.com/AnhNhan/terabox-rs              # the CLI, onto PATH
nix profile install git+https://github.com/AnhNhan/terabox-rs#terabox-ui   # the window
nix run git+https://github.com/AnhNhan/terabox-rs -- ls /                  # one shot
nix build git+https://github.com/AnhNhan/terabox-rs                        # ./result/bin/terabox
```

From a clone: `nix build` / `nix run . -- …`, `nix build .#terabox-ui`, or `nix develop` (dev shell
with cargo/rustc/clippy/rustfmt) then `cargo build --release`. `cargo install terabox` will work
once the crate is published.

Installed from the flake on Linux, `terabox-ui` is also a desktop application: it puts **Tera RS**
in the start menu and opens a TeraBox link you click in a browser — into the Share view, resolved,
with nothing downloaded until you say so. Clicking a link while the window is already open hands it
to that window instead of starting a second session. (One gap on Wayland: this `dioxus-native`
gives the window no app id, so a taskbar cannot group it with its menu entry. X11 and XWayland
group fine.)

### NixOS / Home Manager module

To install system-wide or per user:

```nix
# configuration.nix
imports = [ terabox-rs.nixosModules.terabox ];
programs.terabox.cli.enable = true;   # terabox, onto PATH
programs.terabox.gui.enable = true;   # the window, with its menu entry
programs.terabox.defaultDownloadDir = "/srv/terabox";             # unless something closer says
programs.terabox.accounts."anh.nguyen".downloadDir = "/mnt/nas";  # …or per account
```

The same options exist in `homeManagerModules.terabox`. What a module declares sits **below**
`~/.config/terabox/config.toml`, so the app's own settings — and `--to` on any single command —
still win, and nothing declared is ever written back into your config.

Then teach your shell its names: `eval "$(terabox completions bash)"` — zsh, fish, powershell and
elvish scripts come from the same command.

## Usage

```sh
terabox auth login                      # prompts; --password-stdin, TERABOX_PASSWORD;
                                        #   --as NAME names the profile, else it comes from the address
terabox auth login --code 123456        # finish a challenge on a machine without a TTY
terabox auth status --json              # the active account; --all asks every profile in turn
terabox auth list                       # every profile: account, where its secrets live, session age
terabox auth switch work                # make one the active account (`use` also works)
terabox auth logout work [--all]        # delete a profile's session and stored password
terabox --account work ls /             # act as that profile for this one command
TERABOX_ACCOUNT=work terabox ls /       # the same, for scripts and cron

terabox get "https://1024terabox.com/s/1AbcDeFg" --to ~/Downloads  # share link: direct dlinks, save-to-drive fallback
terabox get "/Media/book.pdf" --to ~/Downloads   # resumes where a killed run stopped
terabox get /Media -r --to ~/Downloads           # a whole folder tree (4 free / 24 premium)
terabox get /Media -r --dry-run                  # plan downloads/skips/folders without transferring
terabox put ~/notes.md --to /docs                # up into the drive; /docs is created if missing
terabox put ./shots -r --to /Photos/2026         # a folder tree, reproduced under the named folder
terabox put ./shots -r --to /Photos --dry-run    # preview uploads/skips/collisions before sending
terabox put big.zip --to /docs --force           # name taken: keeps both, reports where it went
terabox transfers list                           # incomplete downloads & uploads left in state dir
terabox transfers clean --older-than 30d         # prune stale partials & upload manifests

terabox ls /Media --limit 50
terabox ls /Photos --live                        # ask the drive; show nothing from the listing cache
terabox search vacation --dir /Media             # recursive name search; --folders-only for dirs
terabox du /Media                                # count files, folders, and total bytes
terabox dupes /Photos -r                         # find exact-size+MD5 duplicates (-d / -N to delete)
terabox mkdir /Media/Archive                     # create folder (refuses if already taken)
terabox rename /Media/old.md new.md              # rename in place
terabox mv /a /b /Media                          # move (a single source can rename)
terabox cp /a /b /Media                          # server-side copy (`copy` alias)
terabox del /docs/old.md /docs/scratch           # asks first on a terminal; --yes for scripts

terabox share /Photos/2026                       # create a public link; --period 7, --password ab12
terabox share list [--active]                    # list share links created by the active account
terabox share cancel 123456789012 --yes          # revoke created share links by ID
terabox save "https://terabox.com/s/1AbcDeFg" --to /Media   # save a share into your drive
terabox link "https://www.terabox.com/s/1AbcDeFg" [--full]  # read a link without signing in

terabox trash list [--limit 200]                 # list recycle bin items (fs_id, path, days left)
terabox trash restore 1000000000000001           # restore recycle bin items back to Drive
terabox trash delete 1000000000000001 --yes      # permanently delete specific recycle bin items
terabox trash clear --yes                        # empty the entire recycle bin permanently

terabox cache clear                              # forget every cached listing; `cache clear NAME` for one profile
terabox mcp serve                                # MCP server over stdio JSON-RPC
terabox completions bash                         # or zsh/fish/powershell/elvish
terabox --wire-dump /tmp/tb.jsonl auth status    # sanitized transcript, for filing API drift
```

### Exit codes

`0` ok (including a live ask the account was locked out of, answered from the listing cache — the
age and refusal are named in the output) · `1` internal · `2` usage (including a refused name
collision, and a delete nobody authorised with `--yes`) · `3` not authenticated · `4` session
expired · `5` wrong password · `6` challenge unresolvable · `7` network · `8` http status ·
`9` finished short (a pull that lost files, or a search the server stopped mid-walk — read the
report) · `10` rate-limited with nothing to show (the account was throttled and no page was ever
answered — the window measured about a minute, so re-run in ~60s).

Progress is written to **stderr**, so `terabox get ... > log` keeps the report and drops the
animation.

### JSON output

For the commands that can wait (`get`, `put`, and a `search` the server throttled) the `--json`
output is a **stream**, not one document: one JSON object per line as the run goes (`kind`,
`planned`, `started`, `fetched`, `failed`, `notice`, `note`, `stats`, …) and the `{"ok":true,…}`
report envelope as the **final line**. Every other command prints exactly one document. Read the
last line for the result, or the whole stream for liveness; byte arrivals come as a `stats` line
every couple of seconds. The same verdict appears under `data.notices` in the envelope, so a caller
that only reads the result still learns why the run was slow.

A capped line says so out loud rather than leaving a low rate unexplained: a folder pull measures
what one connection delivers when the run starts, and names the gap if throughput then holds far
under it — on stderr as a `notice` event, and in `data.notices`.

## The read cache

Every listing you fetch is kept — encrypted at rest, keyed by account and path, in
`~/.local/state/terabox/listings.cache` (`0600`). When you come back to a folder, or when the
account's frequency-control window is closed and the drive will not answer, `ls` and `search` show
what they already have, with its age named: `from cache (/Photos, 4m old)`, or for a search
`from 12 cached folders, 20m old — 3 folder(s) in this scope were never listed`. Under ten minutes
a folder listing is served with no request at all; past that, the cached rows are shown **and** the
drive is asked, and the answer you see first is followed by `+11 matched that the cache did not
have · 3 cached rows no longer match`. A walk refused mid-way keeps the pages it paid for (exit
`9`); a refusal with something cached answers and exits `0`; a refusal with nothing cached and
nothing to show is `10`.

**This does not save asks.** The cache is a mirror of the drive, not a substitute for it: it removes
waiting and survives a lockout, and it does not make the ~minute window shorter, cheaper or less
likely to be earned. A search is answered by matching the key against the listings on hand — there
is no search-result cache — so its coverage is stated with its rows and never as the whole drive.
The one exception is the ten-minute no-ask tier, and it is blind in both faces for as long as it
lasts: a file you added in the official app can be missing from a folder you list in this window for
up to ten minutes. `--live`, or the window's Refresh, is the answer to that.

**If you script it:** under `--json`, `data.entries` is *only ever* the drive's own answer, so it is
empty whenever the cache answered instead — read `data.cached.entries` then, and `data.asked` /
`data.refusal` to tell "nothing was asked" from "asked and refused" from "asked and empty".
`jq '.data.entries[]'` printing nothing on a warm cache is the shape working as designed, not a bug.

`--live` on `ls` and `search` skips the cache and asks; `terabox cache clear [NAME]` drops every
account's listings or one profile's, reporting counts by account and never a file path; removing a
profile with `auth logout` drops its listings with it. The store is bounded by bytes (16 MiB), and
the oldest-fetched listings go first. If no keyring is reachable there is no disk cache at all —
memory only, never plaintext. The window's `Cache listings (encrypted)` toggle is on by default and
its **Refresh** forces the live ask.

## Development

```sh
nix develop                              # cargo/rustc/clippy/rustfmt at the workspace MSRV (1.91)
cargo build --release                    # the CLI; -p terabox-ui for the window
NO_COLOR=1 cargo fmt --all --check \
  && cargo test --workspace \
  && cargo clippy --workspace --all-targets -- -D warnings
```

The renderer stack pins the MSRV at **1.91**; CI proves the build on exactly that floor. The
desktop face carries one vendored upstream fix (`vendor/blitz-dom`, see its `README.md` and
`NOTICE`); `crates/terabox-ui/SPEC.md` records the renderer pin and the Dioxus alpha rules.

## Disclaimer

`terabox-rs` is an independent, unofficial client built against TeraBox's undocumented web API and
is not affiliated with, endorsed by, or sponsored by TeraBox or Flextech.

- **Use at your own risk.** This software is provided **"as is"**, without warranty of any kind,
  express or implied. The authors and contributors assume no responsibility or liability for any
  consequences arising from its use.
- **Account & Terms of Service.** Using an unofficial client — especially automated scripts or
  high-concurrency transfers — may violate TeraBox's Terms of Service and can trigger captchas,
  rate limits, temporary lockouts, or account suspension/termination. You are solely responsible
  for ensuring your usage complies with TeraBox's terms and applicable laws.
- **Data safety.** Commands such as `put`, `mv`, `del`, `dupes -d`, and `trash delete`/`clear`
  modify or permanently remove real data in your drive, and downloads write to your local disk.
  Because the upstream API is undocumented and may change without notice, bugs or API drift could
  cause unexpected behaviour or data loss. Always keep independent backups of important files.

## Licence

MIT OR Apache-2.0 — see [`LICENSE-MIT`](LICENSE-MIT) and [`LICENSE-APACHE`](LICENSE-APACHE).

Bundled third-party assets keep their own licenses: the embedded fonts (Space Grotesk, IBM Plex)
are SIL OFL 1.1 (`crates/terabox-ui/assets/fonts/OFL.txt` + `NOTICE.md`), and the vendored
`blitz-dom` is MIT OR Apache-2.0 with MPL-2.0 and OFL components (`vendor/blitz-dom/NOTICE`).

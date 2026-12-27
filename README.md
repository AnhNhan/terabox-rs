# terabox-rs

A native Rust client for [TeraBox](https://www.terabox.com/): resolve and download shared links,
browse your drive, and drive it all from a script or an agent — without the official desktop app.

> **Unofficial.** Not affiliated with, endorsed by, or sponsored by TeraBox or Flextech. Built
> against TeraBox's undocumented web API; also stated in `terabox --version`.

## Why

The official Linux client is a ~819 MB Electron bundle that depends on legacy GTK libraries recent
distributions and NixOS no longer ship, has no headless mode, and offers nothing to script.
terabox-rs is one small static binary: `--json` on every command, resumable downloads, typed
failure reasons, and an MCP server.

## Status

Building. Shipped: the auth spine (credential login with the verification challenge, either
interactively or resumed with `--code`), session storage, `terabox auth status`, `terabox ls`, and
`terabox link` for reading a share link without signing in. `terabox get <path>` downloads from the signed-in drive: a single file, or a whole folder tree with
`-r`, streamed to a `.part`, resumable
across a kill, with an animated bar showing files and bytes done, measured throughput and an ETA.
`terabox transfers list` shows what a killed run left behind and `transfers clean --older-than 30d`
prunes it.
`terabox put <local>… --to <drive folder>` is the mirror of `get`: files and folder trees go up
into a drive folder that is created, with its parents, when missing. Every file travels as blocks —
a 27-byte text file is one block, a 10 GB archive a thousand — hashed once locally and sent to the
upload host the drive itself names; a run killed mid-upload leaves a
manifest and the re-run asks the drive which blocks it still wants before sending anything again.
A finished file is checked against the drive's own listing — length gates it, since the service's
recorded digest describes its stored form rather than the bytes. A name the drive already holds at
the same length is skipped as delivered, so re-running a killed push finishes it instead of
duplicating it; a name held by different bytes is refused before any byte moves, and `--force`
uploads anyway and reports the name the drive actually filed it under, because this service offers
no in-place replace.
Several accounts live in one config as named profiles: `auth list`
shows them and which one is active, `auth switch <name>` makes one the default, and `--account <name>`
or `TERABOX_ACCOUNT` runs a single command as another account — with more than one registered and
none active, a command refuses rather than guessing. `terabox auth login` answers the server's
anti-bot drag puzzle by itself — no browser, no second step. `terabox get <share-link>` resolves the share, walks its tree, and
downloads the files **directly** — the server hands the desktop-dressed session a signed link
per file, so nothing is copied into your drive and no save quota is spent. If the direct link
is ever refused, the run falls back to batching the share into your drive (in batches sized by
the account's own server-announced save limit — 20 on free accounts, more on premium), pulling
from there, and deleting the copies; any anti-bot puzzle raised on the way is solved headlessly
(`--no-solve-captcha` opts out). A download that dies at the transport level — or merely goes silent: an idle watchdog catches
edges that stop sending without closing — re-mints its link and retries once, resuming where it
stopped; CDN edges do go sick, and a fresh link heals it.
Both CLI downloads (`terabox get`) and uploads (`terabox put`) as well as MCP transfers default concurrency to **4** parallel files on free/unknown accounts and **24** on premium accounts (`--concurrency N` overrides); concurrent runs on the same client instance share a single transfer slot pool. An MCP server (`terabox mcp serve`) speaks stdio JSON-RPC over the same operation set, including `trash_*` and `share_*` tools, background transfer jobs (`get`/`put` + `job_status`/`job_cancel`), and `--dry-run` planning.

A native desktop window, `terabox-ui`, is built on Dioxus Native (Blitz) over the same operations:
browse the drive, inspect and restore the recycle bin (**Trash**), open or manage your **Shares**, watch transfers live, and manage accounts. It is an
optional second binary — the headless CLI above remains the primary, scriptable deliverable. Build it
with `cargo build -p terabox-ui` (or `nix build .#terabox-ui`); see `crates/terabox-ui/SPEC.md` for the
renderer pin and the one vendored upstream fix it carries.

## Install

Tagged releases ship prebuilt binaries — Linux x86_64 (glibc tarball, `.deb`, `.rpm`, plus a static musl build),
Linux aarch64 (glibc tarball, `.deb`, `.rpm`), and Windows x86_64 — attached to the
[GitLab release](https://gitlab.com/terabox-rs/terabox-rs/-/releases) next to a `SHA256SUMS.txt`.
Each archive and Linux package carries both faces: the `terabox` CLI and the `terabox-ui` window
(with the `.deb` and `.rpm` packages also installing the desktop entry and icon). The static musl
archive is the exception and ships the CLI alone — a fully static binary cannot load the libraries
the window needs at runtime, and the headless artifact is meant to hold no GUI toolkit anyway.
macOS universal (x86_64 + aarch64) is built too when a Mac runner is available; Apple's licence
only permits building on Apple hardware, so it cannot be cross-built from the Linux CI image.

The Linux **glibc** archives assume a Freedesktop-style system, and that applies to the window
only. `terabox` is fully self-contained; `terabox-ui` links `libfontconfig` and loads wayland, X11,
xkbcommon and the Vulkan loader at runtime, so those have to be where an ordinary distro puts them.
On NixOS or Guix they are not, and the downloaded binary stops before it starts —
`error while loading shared libraries: libfontconfig.so.1`. Install the window from the flake
instead: it wraps `terabox-ui` with exactly that library set.

With Nix (Linux and macOS), the flake builds the same release binary — tests included:

```sh
nix profile install git+https://gitlab.com/terabox-rs/terabox-rs              # the CLI, onto PATH
nix profile install git+https://gitlab.com/terabox-rs/terabox-rs#terabox-ui   # the window
nix run git+https://gitlab.com/terabox-rs/terabox-rs -- ls /                  # one shot
nix build git+https://gitlab.com/terabox-rs/terabox-rs                        # ./result/bin/terabox
```

From a clone: `nix build` / `nix run . -- …`, `nix build .#terabox-ui`, or `nix develop` (dev shell
with cargo/rustc/clippy/rustfmt) then `cargo build --release`; `cargo install terabox` will work
once the crate is published.

Installed from the flake on Linux, `terabox-ui` is also a desktop application: it puts **Tera RS** in
the start menu and opens a TeraBox link you click in a browser — into the Share view, resolved, with
nothing downloaded until you say so. Clicking a link while the window is already open hands it to that
window instead of starting a second session. (One gap on Wayland: this `dioxus-native` gives the
window no app id, so a taskbar cannot group it with its menu entry. X11 and XWayland group fine.)

To install it that way for a whole system, or per user:

```nix
# configuration.nix
imports = [ terabox-rs.nixosModules.terabox ];
programs.terabox.cli.enable = true;   # terabox, onto PATH
programs.terabox.gui.enable = true;   # the window, with its menu entry
programs.terabox.defaultDownloadDir = "/srv/terabox";            # unless something closer says
programs.terabox.accounts."anh.nguyen".downloadDir = "/mnt/nas";  # …or per account
```

The same options exist in `homeManagerModules.terabox`. What a module declares sits **below**
`~/.config/terabox/config.toml`, so the app's own settings — and `--to` on any single command —
still win, and nothing declared is ever written back into your config.

Then teach your shell its names: `eval "$(terabox completions bash)"` — zsh, fish,
powershell and elvish scripts come from the same command.

## Usage

```sh
terabox auth login                      # prompts; --password-stdin, TERABOX_PASSWORD;
                                        #   --as NAME names the profile, else it comes from the address;
                                        #   anti-bot drag puzzles are solved headlessly inline
terabox auth login --code 123456        # finish a challenge on a machine without a TTY
terabox auth status --json              # the active account; --all asks every profile in turn
terabox auth list                       # every profile: account, where its secrets live, session age
terabox auth switch work                # make one the active account (`use` also works)
terabox auth logout work [--all]        # delete a profile's session and stored password
terabox --account work ls /                       # act as that profile for this one command
TERABOX_ACCOUNT=work terabox ls /                 # the same, for scripts and cron
terabox get "https://1024terabox.com/s/1AbcDeFg" --to ~/Downloads   # share link: direct per-file dlinks; falls back to save-to-drive if ever gated
terabox ls /Media --limit 50
terabox search vacation --dir /Media              # recursive name search; --folders-only for dirs
terabox du /Media                                 # count files, folders, and total bytes
terabox dupes /Photos -r                          # find exact-size+MD5 duplicates (-d / -N to delete)
terabox get "/Media/book.pdf" --to ~/Downloads   # resumes where a killed run stopped
terabox get /Media -r --to ~/Downloads         # a whole folder tree, several files at once (4 free / 24 premium)
terabox get /Media -r --dry-run                # plan downloads/skips/folders without transferring
terabox put ~/notes.md --to /docs              # up into the drive; /docs is created if missing
terabox put ./shots -r --to /Photos/2026       # a folder tree, reproduced under the named folder
terabox put ./shots -r --to /Photos --dry-run  # preview uploads/skips/collisions before sending
terabox put big.zip --to /docs --force         # name taken: keeps both, reports where it went
terabox transfers list                         # incomplete downloads & uploads left in state dir
terabox transfers clean --older-than 30d      # prune stale partials & upload manifests; named first
terabox mkdir /Media/Archive                   # create folder (refuses if already taken)
terabox rename /Media/old.md new.md            # rename in place; `mv /a /b /Media` moves (single can rename)
terabox cp /a /b /Media                        # server-side copy (`copy` alias; single source can rename)
terabox share /Photos/2026                     # create a public link; --period 7, --password ab12
terabox share list [--active]                  # list share links created by the active account
terabox share cancel 388362941653 --yes        # revoke created share links by ID
terabox save "https://terabox.com/s/1AbcDeFg" --to /Media   # save share into drive (`share save` too)
terabox trash list [--limit 200]               # list recycle bin items (`fs_id`, path, days left)
terabox trash restore 1078641510903497         # restore recycle bin items back to Drive
terabox trash delete 1078641510903497 --yes    # permanently delete specific recycle bin items
terabox trash clear --yes                      # empty the entire recycle bin permanently
terabox del /docs/old.md /docs/scratch         # asks first on a terminal; --yes for scripts
terabox link "https://www.terabox.com/s/1AbcDeFg" [--full]  # read a link without signing in
terabox mcp serve                              # MCP server over stdio JSON-RPC
terabox completions bash                       # or zsh/fish/powershell/elvish; eval it or save it
terabox ls /Photos --live                      # ask the drive; show nothing from the listing cache
terabox cache clear                            # forget every cached listing; `cache clear NAME` for one profile
terabox --wire-dump /tmp/tb.jsonl auth status   # sanitized transcript, for filing API drift
```

Exit codes: `0` ok (including a live ask the account was locked out of, answered from the listing
cache — the age and the refusal are named in the output) · `1` internal · `2` usage (including a
refused name collision, and a delete nobody authorised with `--yes`) · `3` not authenticated ·
`4` session expired ·
`5` wrong password · `6` challenge unresolvable · `7` network · `8` http status · `9` finished
short (a pull that lost files, or a search the server stopped mid-walk — read the report for
which) · `10` rate-limited with nothing to show (the account was throttled, the client's own waits
did not outlast it, and no page was ever answered — the window measured about a minute, so re-run
in ~60s). Progress is written to
stderr, so `terabox get ... > log` keeps the report and drops the animation.

For the commands that can wait (`get`, `put`, and a `search` the server throttled) the `--json`
output is a **stream**, not one document: one
JSON object per line as the run goes (`kind`, `planned`, `started`, `fetched`, `failed`, `notice`,
`note`, `stats`, …) and the `{"ok":true,…}` report envelope as the **final line**. Every other command still
prints exactly one document. Read the last line for the result, or the whole stream for liveness; byte
arrivals arrive as a `stats` line every couple of seconds rather than one per chunk. The same verdict
appears under `data.notices` in the envelope, so a caller that only reads the result still learns why
the run was slow.

A capped line says so out loud rather than leaving a low rate unexplained: a folder pull measures what
one connection delivers when the run starts, and names the gap if throughput then holds far under it —
ever on stderr, as a `notice` event, and in `data.notices`.

## The read cache

Every listing you fetch is kept — encrypted at rest, keyed by account and path, in
`~/.local/state/terabox/listings.cache` (`0600`). When you come back to a folder, or when the account's
frequency-control window is closed and the drive will not answer, `ls` and `search` show what they
already have, with its age named: `from cache (/Photos, 4m old)`, or for a search `from 12 cached
folders, 20m old — 3 folder(s) in this scope were never listed`. Under ten minutes a folder listing is
served with no request at all; past that, the cached rows are shown **and** the drive is asked, and the
answer you see first is followed by `+11 matched that the cache did not have · 3 cached rows no longer
match`. A walk refused mid-way keeps the pages it paid for (exit `9`); a refusal with something cached
answers and exits `0`; a refusal with nothing cached and nothing to show is `10`.

**This does not save asks.** The cache is a mirror of the drive, not a substitute for it: it removes
waiting and survives a lockout, and it does not make the ~minute window shorter, cheaper or less
likely to be earned. A search is answered by matching the key against the listings on hand — there is
no search-result cache — so its coverage is stated with its rows and never as the whole drive. The one
exception is the ten-minute no-ask tier, and it is blind in both faces for as long as it lasts: a file
you added in the official app can be missing from a folder you list in this window for up to ten
minutes. `--live`, or the window's Refresh, is the answer to that.

**If you script it:** under `--json`, `data.entries` is *only ever* the drive's own answer, so it is
empty whenever the cache answered instead — read `data.cached.entries` then, and `data.asked` /
`data.refusal` to tell "nothing was asked" from "asked and refused" from "asked and empty".
`jq '.data.entries[]'` printing nothing on a warm cache is the shape working as designed, not a bug.

`--live` on `ls` and `search` skips the cache and asks; `terabox cache clear [NAME]` drops every
account's listings or one profile's, reporting counts by account and never a file path; removing a
profile with `auth logout` drops its listings with it. The store is bounded by bytes (16 MiB), and the
oldest-fetched listings go first. If no keyring is reachable there is no disk cache at all — memory
only, never plaintext. The window's `Cache listings (encrypted)` toggle is on by default and its
**Refresh** forces the live ask.

## Licence

MIT OR Apache-2.0 — see [`LICENSE-MIT`](LICENSE-MIT) and [`LICENSE-APACHE`](LICENSE-APACHE).

Bundled third-party assets keep their own licenses: the embedded fonts (Space Grotesk, IBM Plex)
are SIL OFL 1.1 (`crates/terabox-ui/assets/fonts/OFL.txt` + `NOTICE.md`), and the vendored
`blitz-dom` is MIT OR Apache-2.0 with MPL-2.0 and OFL components (`vendor/blitz-dom/NOTICE`).

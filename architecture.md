---
id: terabox-rs-architecture
type: architecture-design
status: active
title: terabox-rs architecture
parent: terabox-rs-goal-and-requirements
---

# terabox-rs architecture

## Shape

A Cargo workspace of three crates. `terabox-core` is the library — TeraBox wire protocol, sessions,
transfers, drive operations, config, errors. `terabox` is the binary — the human CLI and the MCP
server. `terabox-ui` is a second binary — the native desktop window, a presentation face over the
same ops layer (see its module spec). MSRV is Rust 1.91, one floor for all three crates. Nothing the
CLI or the core builds on asks for it — the language needs 1.88 (edition 2024, let-chains), the
Linux secret-store chain (`keyring` -> `secret-service` -> `zbus`, through `uuid`) needs 1.89 — but
the renderer stack does: `blitz-dom` (the vendored copy too), `blitz-html`, `blitz-paint`,
`blitz-shell`, `blitz-traits`, `stylo_taffy` and `accesskit_xplat` all declare 1.91, the ceiling of
the lock. One floor is forced, not chosen. `terabox-ui` is a workspace member; cargo refuses to
compile any package whose `rust-version` exceeds the active toolchain, and `resolver = "2"` offers
no per-crate MSRV fallback, so no whole-workspace command — CI's `clippy --workspace`, its
`test --workspace`, every release build — can run at 1.89. A separate, lower CLI claim would be a
number nothing verifies, so `terabox-core` carries 1.91 as well; it reclaims 1.89 only if the UI
leaves the workspace, or if every command is split with `-p`. The ceiling is what crates declare,
not what they need: 202 locked crates publish no `rust-version` at all, which is why the CI image
rather than this paragraph is the test.

`terabox-core` is designed as a published 0.x crate even while nothing is published: its public
surface is documented, versioned, and changeloged, and CLI concerns never leak into it. That keeps
the eventual `cargo publish` a packaging step rather than an API redesign.

```mermaid
flowchart TD
  H[human terminal] --> C[terabox bin: clap command tree]
  A[agent / MCP client] --> M[terabox mcp serve: tools]
  J[--json caller] --> C
  C --> O[core: ops layer]
  M --> O
  O --> T[transfer engine]
  O --> D[drive + share]
  T --> W[wire: TeraBox HTTP API]
  D --> W
  O --> S[session / auth]
  S --> W
  W --> K[cookie jar, jsToken, bdstoken]
  O --> ST[state: config, secrets, transfers]
```

## The one contract: an ops layer every face shares

Human CLI, `--json`, MCP tools, and the desktop window are four renderings of one operation set.
Every capability in the goal doc is a method on the core ops layer, and the presentation crates only
bind arguments and format results. This is what makes goal 5 ("no stdout scraping") true by construction rather than by
discipline: if an operation is not on the ops layer, no face can offer it.

Typed results, never strings: each op returns a `serde`-serializable outcome or a `TeraBoxError`.
Progress is an event stream the transfer engine emits, which the CLI renders with `indicatif`, the
desktop window folds into its transfer rows, and the MCP server folds into a per-job snapshot — so
an agent polling `job_status` sees the same byte counts a terminal does. MCP transfers are
background jobs polled by id rather than `notifications/progress`, because a multi-GB pull outlives
any client's request timeout (see *The MCP face*).

## Command surface

Shipped now: `terabox auth login [--password-stdin] [--code N] [--save-password] [--as NAME] [--force]`,
`auth status [--all]`, `auth list`, `auth switch NAME` (`use` alias), `auth logout [NAME] [--all]`,
`auth pending`, `ls [PATH] [--limit] [--live]`, `search KEY [--dir PATH] [--no-recursion] [--folders-only] [--limit N] [--live]` (name search over
the signed-in drive, recursive under `--dir` by default; `api/search` walked in pages of 100 up
to **30 pages for every search** — the recorded decision, because folder matches hide among
thousands of file matches on a file-heavy drive. The contract is live-confirmed, no `jsToken`
demanded; the server honors no global time ordering and its pagination shifts between runs
(live-observed), so the walk dedupes by path and counts what it asked (`seen` in the report).
A capped answer reports which bound stopped it and never renders as the whole truth; an empty
answer distinguishes "never asked" from "asked N, kept none". Freq control (`errno 31034`,
earned by a burst of pages) is the wire's decision, not this command's: the refused page is re-asked
after 1 s, 2 s, 4 s, every page after the first goes out a `page_pace()` later whatever the server
has done so far, and a refusal that outlives its waits either stops the walk with the pages it holds
(`reason: "rate-limited"`, `stopped_by`, `pages`, exit `9`) or, on the first page with nothing in
hand, fails as `RateLimited` at exit `10` — see *Throughput and pacing under refusal*. The window
measured about a minute, which the per-request patience deliberately does not try to cover; the
figure is in the hint instead. `--folders-only`
filters during the walk, so the limit counts folders and file-only pages cost requests but end
nothing; human rows carry each match's full path, because a recursive answer spans folders and
a bare name does not say where the match lives),
`link LINK [--per-dir] [--depth] [--max-requests] [--password CODE] [--full]`, `get SOURCE [--to DIR] [--force]
[-r|--recursive] [--allow-root] [--depth N] [--concurrency N] [--spans N] [--pre-count]
[--save-to PATH] [--keep-copy] [--no-solve-captcha] [--password CODE] [--dry-run]`, `put SOURCE… [--to PATH] [-r|--recursive]
[--force] [--concurrency N] [--dry-run]` (the upload mirror of `get`: local files or trees into a named drive
folder, created with its parents when missing, drive root when `--to` is omitted; both `get` and `put`
default `--concurrency` via `Ops::default_concurrency` — `4` on free/unknown accounts, `24` on premium —
unless overridden, and concurrent transfers on one `Ops` instance share one transfer slot pool; `--dry-run` inspects local/drive/share trees without creating folders, minting dlinks,
or mutating state), `du [PATH]`, `dupes [PATH] [-r] [-d] [-N|--noprompt]`, `save LINK [--to PATH] [--password CODE]`,
`del PATH… [--yes]` (delete drive paths; confirmation-gated on a terminal, `--yes` obligatory
without one, and the drive root refused with no flag at all), `mkdir PATH`, `rename PATH NAME`,
`mv PATH DIR` (`move` alias; drive writes that refuse by name before anything moves — a taken
target is `TargetExists`, a missing source or move-destination is `NoSuchPath`, the root is
guarded, and no force flag exists because the service ignores `ondup=overwrite`), `share PATH… [--period DAYS]
[--password CODE]`, `share save LINK [--to PATH]`, `share list [--limit N] [--active]`, `share cancel SHARE_ID… [--yes]`
(create, list, revoke, or save share links; listing reads `share/teratransfer/sharelist` and revocation
is confirmation-gated), `trash list [--limit N]`, `trash restore FS_ID…`, `trash delete FS_ID… [--yes]`,
`trash clear [--yes]` (recycle-bin inspection, restoration with cache invalidation, and confirmation-gated
permanent removal), `completions SHELL`
(bash/zsh/fish/powershell/elvish, generated from the live parser), `mcp serve` (the MCP face over
stdio — the same operations as tools for agents and other programs; see **The MCP face**), `transfers list`, `transfers clean --older-than <dur>
[--force]`, global `--json`, `--wire-dump`, and global `--account NAME` (the multi-account switch: every
command can act as a named profile, including a browser-imported one; see **Accounts and switching**),
with `TERABOX_PASSWORD` as the non-interactive credential source and `TERABOX_ACCOUNT` as the
non-interactive account selector. `--live` on the two reading commands asks the drive and shows
nothing from the store; `cache clear [NAME]` drops every account's cached listings or one profile's,
reporting counts **by account** and never a drive path (the paths are the private thing being
dropped) — the hygiene surface in full, because a cache a user cannot inspect or empty is a cache they
have to distrust. A profile removed by `auth logout` has its listings dropped with it.
There is deliberately no `cache status` command: offered and declined, because the age and coverage
are already on every answer the store gives. `get` takes a drive path or an `http(s)`
share link; the share half resolves and guards like the drive half, then downloads **directly**:
`share/download` hands the desktop-dressed session a signed dlink per file — no drive copy, no
save quota, no cleanup. Where the server refuses the direct link with its verify gate, the run
falls back to the save-to-drive route (≤20-file batches, pull, delete the copy), and only a
refusal that survives both reports `ShareVerifyRequired` (see the live-confirmed section). Both
`auth login` and the share routes answer the server's anti-bot drag challenge headlessly
(`captcha`); `--no-solve-captcha` opts the share side out.
Protected shares are unlocked before any read: `share/verify` (web dressing, `surl` without the
leading `1`, form `pwd`) runs on the anonymous session, and its unlock cookie rides into the
authenticated half through the merge-seed. A caller password (`--password`, or the window's field)
overrides the link's own `?pwd=`; a blank override keeps the embedded one. A wrong password is
`SharePasswordWrong`; verify's image challenge (`errno -62`) is reported as `ChallengeUnresolvable`
and not answered headlessly — the naming rides the ERROR log because the variant is payload-less
and shared with the login flow. The endpoint shape is unconfirmed-live from this client; the
explicit `BDCLND` seed beside the
jar-absorbed cookie is a Baidu-lineage assumption, harmless if the name turns out wrong here.
`TERABOX_LIST_PAGE_SIZE` bounds
listing page size for tests, and `TERABOX_NO_KEYRING` the secret backend. `auth_captcha` answers an image
challenge by resubmitting credentials, which is why a resumed (`--code`) invocation cannot answer a
captcha — it has no password to resubmit, and the CLI reports that as a pending challenge instead of
spinning.

## Accounts and switching

Several accounts live in one config as named profiles, one active per install. The rule a command
follows is one line: `--account NAME` (or `TERABOX_ACCOUNT`, both resolved by the face) names the
profile, otherwise the `active` profile does. Naming a profile that is not registered is
`NoSuchAccount` (exit `2`), not `AuthRequired` — telling someone with a typo to go log in would send
them off to create a third account. Registered accounts with nothing active is `NoActiveAccount`,
which **keeps `AuthRequired`'s exit code `3`**: to a caller both mean "this command ran against no
session". There is no silent fallback to the sole profile once accounts exist — a command running as
an account nobody chose is the failure this area exists to prevent.

A profile's name is `--as NAME`, or the email's local part with characters that would make it awkward
to type or to quote in TOML folded to `-`, suffixed `-2`/`-3` on collision. Signing in registers the
profile *before* the first request and activates it on the way out: registering first is what lets an
SSH drop finish a challenge later by name (`auth pending` reports the profile for exactly that
reason), and activating is what makes "I logged in, now use it" one command instead of two.

Re-login over a name that holds a **different** identity needs `--force`, so a mistyped `--as` cannot
quietly log the user out of another profile. The same identity under the same name is never refused:
that is how a dead session gets refreshed. `auth logout` deletes the session *and* any opted-in
password, and clears the active pointer rather than re-pointing it at a neighbour.

Two decisions the code cannot show:

- **Secrets stay keyed by the identity** (the account's email address), not by profile name.
  The store already held several sessions under that key, so the registry became a name-lookup layer
  over it instead of a re-keying that would have invalidated every session on disk.
- **The device identity is per profile.** `devuid` is minted into the account entry on first ask, so
  two profiles never present the same device. `[device].devuid` survives only for paths that hold no
  account — an anonymous `link` read on a machine with zero profiles still has to present a
  device-shaped param. `resolve_account` hands back the profile's identity *and* its `devuid` as one
  value, and the desktop-dressed calls take it as an argument: resolving once per command is what
  makes it impossible for one account's cookies to go out with another's device id.

The download directory resolves in one order, and it is specificity first, then layer: `--to`, then
this profile's `target_dir` — the user's file, or a declarative layer where the user left that
profile unset — then the install-wide `[defaults]`, again user-then-declarative, then the working
directory. So a declared directory for one account outranks the user's own install-wide default,
which is the only ordering that makes the declaration usable: anything else is dead for everyone who
ever set `[defaults].target_dir`. The declarative layers are answered where the chain is resolved and
are **never merged into the fields they fill** — `Config::save` writes the user's whole struct, so a
value inherited from a generation would be written into the user's file and outrank the next
declaration after the first one was gone. A layer that exists but does not parse is `ConfigFormat`,
named by file: a machine-generated file that fails to parse is a build bug, and dropping it quietly
hides that bug behind a directory nobody chose. Drive staging stays as it was — `--save-to`, then the
profile's `save_to`, then the client's own folder: nothing declarative names a drive path, and the
modules do not offer one.

Transfer state is **not** account-scoped: a `.part` is keyed by the local target path, so resume works
whichever profile is active. The single-account `[account]` block is refused with `ConfigFormat`
rather than migrated — no account the user never named gets written into their config, and no
half-finished migration can strand one. For the same reason a declarative layer cannot name an
identity: the account registry is the user's file, and a machine-owned hint that could register a
profile would mint accounts nobody logged into.

## Human listing layout

Both listings — `ls` and `link` — render through one row formatter, so the two cannot drift into
two different shapes. A row is `{size:>10}  {date:>16}  {name}{note}`: the size field is right-aligned
because it holds numbers that get compared, the date field is exactly `YYYY-MM-DD HH:MM` wide, and a
value the server did not report is `-` rather than a missing column.

- **The tree indent lives inside the name column.** Drawing it in front of the size field would shunt
  every column rightward as a share nests, which is what made the first version ragged. Root entries
  sit flush and children hang `├── `/`└── `, with a branch that has closed handing down blanks and a
  branch still open handing down its hanging line.
- **A directory puts `d` in the size column, never `0 B`.** The API reports 0 for folders, and `0 B`
  reads as an empty file; `d` is also why the row needs no separate kind column. Directories keep the
  trailing slash too — the slash survives so a name copied from the listing is still recognisable,
  and `--json` keeps the name exactly as the drive stores it.
- **Grey marks the incidental columns.** The size and date columns, `d` included, and the
  `(not listed)` / `… more` annotations are dimmed (`\x1b[90m` … `\x1b[0m`) because the name is what a
  reader is scanning for; the tree and the `EXPIRES` warning stay bright — the warning is the one line
  that changes what the user does next. `d` is dimmed with its column rather than highlighted against
  it: it replaced the kind column, but it still sits where the measurements are, and a bright one
  among grey numbers draws the eye to the least useful thing on the row.
  Colour is applied **after** field padding, since an escape sequence counted inside a padded field
  re-breaks the alignment the padding exists to create. Dimming is emitted only when stdout is a
  terminal and `NO_COLOR` is unset, so a pipe and `--json` see identical plain bytes.
- **A share is named by its title, or by what it contains.** `link` heads the report with the
  title plus the top-level item count. `shorturlinfo` does not always answer with a title, and the
  bare word `share` that used to be the fallback identified nothing about the link being listed, so
  the fallback is now the wording the TeraBox site itself uses: `<first entry> + N more`. A share with
  no title and nothing listed gets no header line rather than an invented one.

## The MCP face

`terabox mcp serve` speaks the Model Context Protocol over stdio (`rmcp`, the Rust SDK): stdout is
JSON-RPC only, logs go to stderr, and no port or daemon is involved — an MCP client launches it as a
child process. It is presentation only, like the CLI: every tool binds one ops call and serializes
the same payload `--json` prints, and a failure carries the same `{kind, message, hint}` object as
MCP `isError` content, so one error vocabulary spans every face. The tool names are the CLI verbs
(`ls`, `search`, `link`, `du`, `dupes`, `get`, `put`, `del`, `mkdir`, `rename`, `mv`, `share`,
`share_save`, `share_list`, `share_cancel`, `trash_list`, `trash_restore`, `trash_delete`,
`trash_clear`, `transfers_list`, `transfers_clean`, `cache_clear`, `auth_status`, `auth_list`,
`auth_switch`, `auth_logout`), each taking an optional `account` resolved
exactly as the CLI's `--account`
(the named profile, else `TERABOX_ACCOUNT`, else the active one — the environment belongs to the
face, core never reads it). `get` and `put` support `dry_run: true` for instant planning without
spawning a job, and resolve tier-aware default concurrency when `concurrency` is omitted; `del`,
`trash_delete`, `trash_clear`, and `share_cancel` all enforce `yes: true`.

Two tool shapes, because a transfer can outlive any client's request timeout. Reads (`ls`, `search`,
`link`) and drive writes (`del`, `mkdir`, `rename`, `mv`, `share`) block and return their result;
`del` demands an explicit `yes: true` (there is no terminal to ask on) and the root is refused, the
same guards the CLI keeps. `get`/`put` return a `job_id` at once and run in the background; the agent
polls `job_status` for a state (`running`/`completed`/`failed`/`cancelled`), a progress snapshot folded
from the same event stream the CLI bars read, and the final report or typed error once settled;
`job_cancel` stops one cooperatively, its partial kept resumable. The job registry is presentation
state mirroring the desktop window's `opsx.rs` (spawn the `*_with_progress` call with a
`CancellationToken`, fold events into a snapshot) — core's ops layer stays the only API. Settled jobs
are kept in memory up to a cap (the oldest evicted, running jobs never evicted) so a long-lived
server does not grow without bound. A client disconnect (stdio EOF) does not cancel running jobs:
they are left to finish and the process exits once they settle. An operator signal (SIGINT/SIGTERM)
instead cancels jobs cooperatively so their partials survive, then exits.

Sign-in is deliberately a CLI step: there is no login tool, so a password never enters an agent's
transcript. The auth tools manage profiles `terabox auth login` already registered; an
unauthenticated call answers `AuthRequired` with the hint to run that command. Goal 5 ("every
operation reachable over `--json` and MCP") holds for operations; interactive credential entry is
the one thing kept CLI-only, by decision rather than omission.

One rustc constraint shapes the share read: `expand_levels` walks folders with
`stream::iter(batch.into_iter().map(|path| async move {…})).buffer_unordered(…)`. The batch paths are
owned (`into_iter`, not `iter`) on purpose — a closure taking `&String` and returning an `async move`
block, fed to `buffer_unordered`, trips rustc's lifetime-generalization limit (rust-lang/rust#104382)
whenever that future is isolated, as boxing it into the MCP router's `dyn Future` handler does. The
CLI hid the bug by composing the future inline; owning the items is what lets every face isolate it.

## Layers

| Layer | Owns | Boundary |
|---|---|---|
| **wire** | Every raw endpoint URL, query parameter, header, and response shape. | The only place that knows TeraBox's API exists. Nothing above it takes an `app_id` or a `bdstoken`. |
| **session** | Credential login, the verification challenge, cookie jar, jsToken/bdstoken refresh, keyring + file-backed secret store, multi-account profiles. | Hands `wire` an authenticated request; reports `AuthExpired` rather than retrying silently. |
| **transfer** | Range-splitting, concurrent fetch, resume, `.part` lifecycle, progress events, cancellation, and the unfinished-job inventory `transfers` reads. | Speaks in `(source file, target path)` pairs; unaware of shares, accounts, or folders. |
| **upload** | The block route: one-pass digests, opening the upload and honouring its answer, per-block resend, commit, the resume manifest, and the post-commit check against the drive's listing. | Speaks in `(local file, drive path)` pairs; as unaware of folders, shares, and accounts as `transfer` is. |
| **digest** | Names the form of the drive's recorded md5: the content digest, the chunked block-list creation record, or neither (`Md5Provenance`). | A report shared by `transfer` and `upload`, never a gate; predicts the block-list record with the same compact JSON framing the commit sends, so the prediction cannot drift from the request. |
| **drive + share** | Listing, search, share resolution, recursive folder walks with pagination, password and expiry handling, save-to-drive. | Turns a pasted link into a set of `(source file, target path)` jobs for `transfer`. |
| **cache** | The read cache: one store of folder listings keyed `(account, path)` with their fetch time, the byte ceiling and its oldest-first eviction, the encrypted `0600` file, the age tiers, and the search derivation over the listings on hand. | Holds pictures, never authority: it answers what the install already paid for and is written by `ops`, never by a face. It does not decide anything about the wire — no request is skipped because of it except inside the no-ask tier, and that exception is `ops`', not the store's. |
| **ops** | The operation set shared by all faces; orchestration and ordering (e.g. save-to-drive then download). | The public API of `terabox-core`. |
| **cap** | The run's throughput expectation (one bounded probe), the shortfall clock, and the composed notice. | Reads the event stream and a link it did not mint; knows nothing about bars, accounts, or which route is pulling. |
| **presentation** | clap command tree, exit-code map, human/`--json` rendering, MCP tool bindings, the desktop window. | No business logic. Two renderings of the same call must produce the same bytes — which is why byte, rate and countdown formatting sits in core (`fmt`) rather than here: a verdict composed in core quotes the same numbers a table prints. |

## Download data flow

Built today, one drive file: `terabox get <path>` → normalise the path → `api/filemetas` resolves the
`dlink` → `transfer` streams the body into `<hash>.part` in the state dir → the length the *response*
decares is checked, the digest is computed and reported → the part is renamed onto its target and the
`.json` removed. An `http(s)` argument is accepted by the surface and reports that share fetching is
not implemented; a folder walk, the concurrency budget, and the per-file range splits described below
are the design this slice leaves for the next one.

The shape still being reached for: share resolves the link (any mirror domain or short link → `surl`)
→ folder walks are listed recursively and paginated → each item becomes a job → `transfer` claims jobs
under a global concurrency budget, opening N parallel ranges per large file → completed parts rename
onto their targets. The budget is the cap that matters: a folder of thousands of files is bounded by
concurrent byte streams, not by a job count, and the walk feeds a queue rather than a collection.
Filling that queue is the *producer's* problem — see **Intake never sets the ceiling**.

## Upload data flow

`terabox put <local>… [--to <drive dir>]` → `ops` turns the local arguments into `(file, drive path)`
pairs — a directory source becomes a directory of its own under the destination, as in a folder pull
in reverse — and settles the drive facts first: quota refused before the network is touched, only
the destination folders that are *missing* created (`api/create` on an existing path answers
success and files a `<name>_<YYYYMMDD_HHMMSS>` twin beside the original — live-confirmed — so
existence is probed first, from listings of the parents rather than from batched `filemetas`,
which collapse a batch holding any missing member to `{"errno":12,"info":[{"errno":-9}]}` and
hide the present ones with it), and a name the destination holds skipped as delivered when its
length matches or refused by name when it does not, unless `--force` → per file, `upload` streams
the source once at 64 KiB to hash every block and the whole,
then opens the upload with `api/precreate` (`rtype=1`, the file's own block digests), which answers
with the id and the blocks the drive still wants — positions (`[0,1]`) on this request shape,
digests on the other, so both spellings are read and an answer with neither is treated as silence:
*absence of evidence is never read as a licence to send nothing*, because an unread `block_list: [0]`
once looked like “the drive holds everything” and committed a file from zero uploaded bytes → each
wanted block goes as a multipart POST named `file` to the host `locateupload` named — the API host
takes no request with a file body at all (`405 Not Allowed`, live-confirmed) — dressed with the web
params, one block in memory per file at a time → `api/create?a=commit` files it by path, length, and
digests → and the drive is then asked what it stored: a `filemetas` read whose length must equal the
bytes that were hashed.

The commit's own answer is trusted with nothing, which the service proved both ways: it reports
`size: 0` for a file that landed perfectly, and its `path` is the one honest field — on a taken name
the drive files the arrival under a name it chose (its `md5` field there is not even hex-shaped), and
verification follows the echo rather than reading the listing of the old occupant. The listing's
recorded md5 is now **named rather than guessed**: for a one-block upload it is the content digest,
for a chunked one it is `md5(JSON.stringify(block_list))` — a digest of the client's own 4 MiB block
digest array, not of the bytes. So it is reported and never gates; the length is the verdict. The
corollary is the stronger one: because the value records *how the entry was made*, identical bytes
can carry two different `md5`s, and `dupes` grouping sees it — see *The recorded md5 is a creation
record, not a content digest*.

A run that died leaves a manifest in `state/terabox/uploads/`, keyed by source path, length, mtime
and destination, listing the blocks accepted with their digests. A re-run trusts it only where the
drive agrees: acceptance is scoped to the upload id that issued it, and a fresh id voids every older
claim — committing on a stale one is answered `31355 "pcs service failed"` (live-confirmed). Blocks
the drive does not ask for are not sent again; the digest pass still reads them, because the
whole-file digest and the collision-free commit need every block accounted for.

## Invariants

- **The recorded md5 is a creation record, not a content digest.** Resolved 2026-11-27: the `md5`
  `api/list`/`api/filemetas` report for a drive file is the content digest when the entry was made
  from a single 4 MiB block, and `md5(JSON.stringify(block_list))` — the digest of the block digests
  the client submitted — when it was made from several. Nothing about the bytes distinguishes the
  two, and the same content can carry two different values: 4,400,000 bytes uploaded in two blocks
  reads back as `2879057833…`, while an instant `/api/rapidupload` claim of those same bytes reads
  back as `9f6422b2…`. Three consequences are therefore fixed:
  1. **No digest the API reports may gate a completion or prove integrity.** The upload verdict is
     the length, and `md5_matched` is a report, never a requirement.
  2. **`dupes` groups by `(size, md5)` and so can miss true duplicates** — a chunked upload beside an
     instant claim of the same bytes, and (derived, not yet measured) the same file uploaded by
     clients whose block size differs, since past `MAX_BLOCKS` the block size grows with the file and
     changes the derived value. A group is a sound answer (its members really are identical); an
     absent pair is not proof of difference. The CLI's `put` note already says a mismatching record
     "does not describe the bytes served" — same fact, one voice.
  3. **The value is predictable**, so the client can check the drive stored exactly the block set it
     was told to, by comparing the read-back field against the client's own `block_list` digest.
     Built as a **report**, not a gate: `transfer` and `upload` classify the record (`digest`) and
     both faces name the form — `content`, `block-list`, or `unknown` — in `md5_provenance` beside
     the digests, and the CLI note says which one it is. The length still decides completeness;
     recognizing the record only turns an unexplained mismatch into a named, expected one. The
     upload prediction is built from the digests the commit actually sent (server-reported digests
     preferred), so a scaled block size past `MAX_BLOCKS` is handled for free; the download side
     derives at the 4 MiB base block and calls anything else `unknown`, never a guess.

- **One output file per source file.** A target path maps to exactly one job, so the duplicate
  copies users hit when retrying by hand cannot be produced by the tool.
- **A push re-run is idempotent.** A name the drive already holds at the asked length is skipped
  and reported under `skipped` — an exit-clean resume, because this service renames rather than
  replaces on a taken name, so re-uploading a finished file can only duplicate it. A folder is
  created only when missing, and existence is read from parent *listings*, never from batched
  `filemetas`: an unread mixed batch hid every present file while a killed 1937-file push was
  re-run, and the resume re-uploaded 52 finished files as timestamped copies while reporting the
  other 416 as collisions (live-confirmed). A listing that fails on a folder the drive just said
  exists stops the run — guessing past it is how finished files become twins.
- **Either complete or explained.** No operation fails quietly: the engine returns a finished file
  or a typed reason.
- **Throughput and pacing under refusal.** Frequency control (`errno 31034`, answered as an
  `errno` inside an HTTP `200`, live-confirmed) is the wire's decision, not the caller's.
  A refused read is re-asked after 1 s, then 2 s, then 4 s (`wire::RATE_LIMIT_WAITS` — 7 s per
  request), and a refusal that outlives them arrives as `RateLimited`. **The patience is not
  sized to the window and is not meant to be:** the window measured 51 s still refused and 65 s
  answered after a burst, so 7 s of per-request waiting cannot outlast it — spending a minute
  inside one request would only spend it on asks that were never going to be answered, so the
  measured figure lives in the *hint* (`error::RATE_LIMIT_HINT`) as advice the client states and
  never acts on.
  What is sized against the window is the **pace**: every page of a paginated walk after the first
  goes out `page_pace()` later, refused or not, because the burst one deep walk causes is paid for
  by the *next* command — the refusal landed on page 1 of a run that had never been refused itself.
  The pace then doubles per refusal the run has survived, up to `PACE_ESCALATION_STEPS` (1 s → 2 s
  → 4 s → 8 s): one schedule answers both "how long to wait before re-asking" and "how fast to go
  on asking", and a walk that keeps being told "too fast" while asking at the speed it was told is
  too fast is arguing with the answer. Writes are never re-sent on this path: a refusal that only
  reached the client would turn a retry into a duplicate action.
  **A refusal mid-walk keeps what it paid for.** The walk stops, the report holds the pages it
  received, `reason` is `"rate-limited"`, and `stopped_by` carries core's own sentence for the
  refusal so no face can re-word a fact about the server; the command exits `9`, the class that
  means "finished, and the report says what is missing". A refusal that answers nothing at all —
  page 1, nothing in hand — stays a failure at `10`, because an empty list presented as an answer
  would claim an absence the walk never verified.
  **When the pacing and the waits both lose, the read cache is what answers.** It is a mirror, not a
  substitute: it does not make the window shorter, cheaper, or less likely, and it is never presented
  as the drive's word. What it buys is that a lockout costs the user an answer they can act on rather
  than nothing, and that navigation inside the no-ask bound costs no request at all. See *The read
  cache is a mirror, not a substitute*.
- **The read cache is a mirror, not a substitute.** A cached answer never replaces the live ask:
  every served listing and every served derivation is followed by the ask, and the ask overwrites the
  picture. The cache exists to remove *waiting* and to survive a lockout — not to reduce requests,
  and no doc, label or sentence in this feature may imply the saving.
  **One exception was chosen, in both faces, and it costs the 'always revalidate' half of the
  deferred-sync rule.** A listing younger than `cache::FRESH_MAX` (10 min) is served with no ask at
  all — not in the window and not in a one-shot command, which the brief left open and the user
  settled explicitly toward latency. The consequence is signed rather than discovered later: a change
  made in the official app or on another device is invisible in **both** faces for up to ten minutes,
  and the only client-side cue is the age label. `--live` and the window's Refresh are the ways to
  refuse the exception, and `asked: false` is how the machine face learns it happened. Raising
  `FRESH_MAX` widens that blind window in every face at once; it is not a per-surface tuning knob.
  **The machine face reports a cache-served answer with an empty `entries`.** `data.entries` is the
  live answer and nothing else, so on a no-ask or refusal-served read it is `[]` while the rows sit in
  `data.cached.entries` — chosen over putting the served rows in `entries` with a source beside them,
  because the second shape is the merge the feature forbids. The cost is explicit: a script written
  against `jq '.data.entries[]'` prints nothing for a command whose human output is a table, and must
  read `cached` when `asked` is false or `refusal` is set. `asked` and `refusal` exist so that
  silence is never ambiguous — an empty `entries` with `asked: true` and no refusal is the drive's own
  verified emptiness; with `asked: false` nothing was asked; with a `refusal` the ask was refused and
  the store answered.
  Age is what makes the picture usable or useless, so it is carried per stored value — one
  `SystemTime` per listing — and read as tiers in one place, `cache.rs`, rather than by each face:
  under `FRESH_MAX` served alone; to `cache::SERVABLE_MAX` (30 d) served, labelled, and refreshed;
  past it not served at all. The rule is why the keys carry an account: `cache.rs` maps
  `(account, path)` → listing, so `auth switch` cannot paint the previous account's drive — path-only
  keys made that a wrong *answer* the moment a listing could be served, and it had been a wrong paint
  all along.
  **A search is answered by derivation, never by a second cache.** The key is matched against the
  cached listings inside the asked scope (`dir`, `recursion`, `folders_only`) using the fields
  `Entry` already carries, so a folders-only search of a tree this install has listed costs no ask —
  and the coverage is said in the same breath as the rows: how many cached folders were read, and how
  many folders inside the scope were never listed. "The whole drive" is a sentence this feature is not
  allowed to say; only a scope it can enumerate is. A derivation that is not young **and** not
  complete never stands in for the ask.
  Invalidation is limited to what this client can know: `delete`, `move`, `rename`, `put`, `mkdir`
  and a share save drop the affected folder's picture and anything inside it, in both faces, from
  core. Another device's change cannot be seen at all, so it is bounded by the fresh tier instead —
  which is what the age label is for. The store is bounded by bytes (`cache::CEILING_BYTES`, 16 MiB,
  sized for a whole-drive browse) and evicts oldest-fetched first; there is deliberately no
  folder-count cap, because a count bounds the wrong thing — it would evict a busy root while leaving
  a thousand empty folders held.
  `--json` keeps the provenance structural: `entries` stays the live answer, the derivation or listing
  served rides in `cached = {entries, folders, holes, age_secs, truncated}`, the comparison in
  `diff = {added, gone}`, and the refusal in `refusal`. They are never merged into one list, and a row
  carries no `source` field — a row's source is a property of the ask, not of the row.
- **A download is verified against its own response, not against the drive's digest.** The recorded
  `md5` is not a digest of the bytes `d.terabox.com` serves. Live evidence, six files (one PDF, five
  JPEGs): served length equalled the recorded `size` in every case, the served bytes were valid and
  byte-identical across refetches and across page shapes, two files the drive hashes alike arrived
  alike, and `api/list` agrees with `filemetas` on every digest — so the drive is self-consistent about
  a number describing some other form of the file. **Confirmed 2026-11-27: that form is the chunked
  upload's creation record** — for a 5,372,669-byte PDF and a 14,158,443-byte share-saved JPEG the
  recorded `md5` equalled `md5(JSON.stringify(block_list))` over 4 MiB blocks of the served bytes
  (compact JSON array of lowercase hex block digests, trailing partial block included), while a
  115,856-byte single-block JPG matched its content digest. The encryption hypothesis is dropped;
  slice-md5 (first 256 KiB) and 1/2/8/16 MiB block sizes were tested and ruled out. Completeness is
  therefore the length the response declares, and the digests are
  reported (`md5`, `md5_expected`, `md5_matched`, and `md5_provenance` naming the record's form)
  rather than enforced: gating on the stored digest
  would fail every download as corrupt when nothing had gone wrong. Truncation stays fatal.
  *(An earlier revision of this bullet claimed documents were served re-rendered. That was inferred
  from one PDF's trailer and is contradicted by the matching lengths and the JPEGs; retracted.)*
- **A killed run leaves bytes, never a half-named file.** Partial bytes live only in the state dir,
  keyed by the target path; the target path is where a *finished* file first appears.
- **A spanned `.part` is never trusted for its length.** Splitting a file preallocates the whole size,
  so length stops being evidence of completeness and only the span record in the sidecar can say the
  file is whole. This is why the "part already holds every byte, so seal it" shortcut — which legitimately
  saves a single-stream resume killed at the boundary — sits *after* the span dispatch: reaching it with
  a hollow file would rename a hole and report a download. A changed `--spans` count discards the record
  rather than reusing it, because the old offsets are not the new offsets, and a span answered `200`
  where `206` belongs is a hard stop: a whole document written at a mid-file offset splices the file's
  beginning into its middle.
- **A response body that never arrived is a transport failure, not a status code.** `send()` used to
  read the body with `unwrap_or_default()`, so a connection that died mid-body or a broken gzip stream
  became an empty string, and an empty body that is not JSON became `http 200:` — a success status
  standing in for a diagnosis, unretryable precisely because a 200 is not a refusal. A capped run
  showed it as a wall of `!` lines naming nothing. The read error now surfaces as `Network`, which is
  what the retry paths already recognise. A 200 with a genuinely unparsable body still reports as
  `HttpStatus`, because that *is* the server answering badly.
- **A mint that fails at transport level is asked again, twice, spread by path.** The pull retry wraps
  `transfer::pull`, so it cannot reach a file whose link was never minted: one refused `share/download`
  used to cost the file outright, and a burst of them cost the run's whole tally of misses. Live evidence
  from a 12-way share pull: the refusals arrive in **bursts that take the whole lookahead window at
  once** — one run logged 17 of them inside the same second, and failures interleaved with successes in
  one contiguous file range, so this is server-side rate limiting, not bad files. A single fixed 400 ms
  sleep therefore sends every victim back into the same burst it just hit; it recovered 17 of 35 refused
  mints (49%). Spreading the delay by hash of the share path across 2 s, with a doubling term, recovered
  20 of 33 (61%) on the same server. Spread by path rather than drawn at random because the schedule must
  stay reproducible for a test and for a `--wire-dump` replay, and it is the *window* that has to stop
  arriving in lockstep — a per-request random draw would not be auditable.
- **`--concurrency` pays in bytes and costs mints, and the notice only says the first part.** The
  exoneration line ("`--concurrency` is the lever that does pay") is true of throughput and is supported
  by the measurement — but the burst refusals above are plausibly *caused* by how many links a wide
  window asks for at once, and that has not been measured at more than one concurrency. So the notice is
  currently silent on the trade-off it may be recommending past. **Unconfirmed**: whether a narrower
  `--concurrency`, or a cap on mint concurrency independent of download slots, trades a little throughput
  for materially fewer lost files. Settling it needs the same share pulled at two settings.
- **Intake never sets the ceiling.** The concurrency budget is the lever that moves throughput (see
  *Throughput, measured on a free account*), and it only pays when a freed download slot finds its link
  already in hand. A puller advances its job stream *only* when a slot frees, so a resolver that waits to
  be asked puts one mint round trip between every pair of files: a share of small files then moves one
  file at a time whatever `--concurrency` says, which is the bug this rule exists to prevent. The share
  route therefore mints a window of links ahead of demand — twice the budget, clamped to 4..32 — and the
  mint handle holds its `sign`/`timestamp` pair behind a lock that is never carried across a request, so
  the window really is concurrent and one retired `errno 112` settles in a single `shorturlinfo` ask for
  the whole window rather than one per file. The window is bounded rather than eager because a dlink lives
  ~600 s: a link that ages out before its slot frees is re-minted by the transport-retry path, costing a
  wasted request and never a lost file. `share/download` cannot be batched out of this — a multi-fid ask
  answers a ZIP bundle, not per-file links — so mint concurrency is the only intake lever. For the same
  reason the desktop `vip` common param is cached even when the membership service refuses it: an ask per
  file would double the cost of filling the queue. An unknown answer is cached only once a session is on
  the wire, so an anonymous read cannot pin the flag for the account that signs in later in the same
  process. The window multiple is chosen, not measured: no live many-small-file share has been timed
  against window size.
  The throughput probe (`cap::probe`) is the one intake request made for a reason other than bytes, and
  it is bounded the same way: one range of a link the route *already minted*, asked at the head of a
  folder pull, buying the measurement the notice is honest about. It never gates a run — a probe that
  cannot answer costs the run its notice and nothing else — it is skipped outright for a `premium`
  session, which can earn no notice and so would pay for no beneficiary, and it is skipped when the
  bounded peek finds no file with work to do, so an all-complete resume still mints nothing and touches
  the download endpoint not at all. The tier is asked for only when there is a link worth probing, so
  that resume makes no `membership/proxy/user` ask either; a pull with work to do pays one uncached
  `tier()` — not the cached `vip` flag, because a notice has to say which tier it judged, and `unknown`
  is not the same answer as `free`.
- **Progress is one event stream, rendered three ways — and judged once.** `progress::Event` (`Kind`,
  `Planned`, `Started`, `Chunk`, `Fetched`, `Uploaded`, `Failed`, `Notice`, `Note`, `Done`) is emitted
  by core, which never names a bar; the binary draws `indicatif` on a terminal that owns its stderr,
  prints plain lines when piped, and streams one JSON object per line under `--json`. The enum is
  serializable so the machine face forwards *these* types rather than a parallel shape of its own: a
  script reading a live run and a script reading the finished envelope cannot be told two stories about
  one transfer. `Fetched` and `Failed` carry the id that opened the row, because a renderer keyed by id
  cannot otherwise retire it. Speed is measured from chunk arrivals (the server reports no rate): a
  two-second window as the headline, that window divided by the files actually in flight, the lifetime
  average behind it, and an ETA only once the denominator can no longer grow — a countdown from a
  partial total is a guess.
  The window that measures all of it (`RateWindow`) lives in core, and so does the single throughput
  verdict (`cap`) that compares a run against what its own line delivered when the run began. This is
  the one place core says what a rate *means*, bending the rule that it only reports what happened: the
  alternative is three renderers re-deriving the same arithmetic, and a bar that explains a stall while
  `--json` reports only a low average leaves the scripted case exactly as confused as the terminal one.
  The sentence is composed once and travels to every face verbatim, and the same record lands in
  `Report.notices` — live so a human sees it, in the envelope so a caller who read only the result still
  learns why the run was slow.

### Throughput, measured on a free account

The ceiling is **per file, not per connection**. Four *different* files fetched concurrently ran
~425 KiB/s each (33 MiB in 19.4 s against 32.7 s sequentially); one 106 MB file fetched with four
byte spans measured 49.6 KiB/s in one sample and 92.0 KiB/s in another, against 62.0 KiB/s for a
single connection. So `--concurrency` across files is the lever that works, `--spans` is the wrong
axis, and its default is **1** — kept as an explicit escape hatch rather than removed, because
bounded ranges are honoured and a spanned download is byte-identical, so the mechanism is sound even
though it does not pay here. There is deliberately no tier-keyed default: no premium measurement
exists, and a number guessed per tier would be invisible when wrong.

The same asymmetry is what a slow run is now *named* for rather than merely displayed. `cap` probes one
bounded range at the head of a folder pull to learn what this line delivers on a single connection, and
says so when the run then holds far under that for a minute. The arithmetic is two numbers, not one:

- **`measured`** — what the probe delivered, in bytes per second, on one connection. This is the figure
  the notice quotes, so it is never adjusted: putting a clamped number in the user's face would be
  quoting a measurement that was not taken.
- **`floor`** — `min(measured, ~425 KiB/s) ÷ 8`, compared against the run's aggregate divided by the
  files in flight.

The bound is a units correction, and a live run is what exposed it. The probe measures one connection
holding the whole line to itself; the run then shares that line between N files, so a per-file rate well
under `measured` is *expected* on a fast line, not evidence of a cap. A 12-way pull holding a healthy
1.9 MiB/s aggregate sits at ~162 KiB/s per file — which against a 1.4 MiB/s probe and no bound
(floor 179 KiB/s) would have been called capped. Bounding `measured` by the per-file ceiling this tier
was measured at fixes both runs: that one stays silent, and the trickled run that motivated the feature
(~8.6 KiB/s per file) still speaks. The bound can only ever lower the floor, so when in doubt it errs
towards silence.

The ~425 KiB/s figure therefore does two jobs and no third: it bounds the expectation from above, and
one-eighth of it is the floor below which a *probe* has measured a ceiling already pressed down (the
daily-volume trickle) rather than the account's headroom — that case is announced at once, because a run
otherwise calibrates to its own throttle and spends hours confirming itself. Dividing the aggregate by
the files in flight remains the whole judgement: an eighth is what separates twelve connections sharing
one connection's bandwidth from twelve connections each getting one. A condition that will not lift gets
**one** sentence per run, not one per tick — a bar that repeated the same verdict every second would
train the user to ignore the only line on screen written for them.

**Unmeasured, and marked as such:** the ÷8 factor and the 60-second sustain are chosen against the one
observation that motivated them — a 12-way folder pull at ~8.6 KiB/s per file, ~49× under — and not
across a sample of runs, so the first false positive or miss is the real calibration. No premium probe
exists, so no premium verdict is offered.

The suspect list names what a client can observe from outside, so it does not include this client's own
link-mint intake — except when `--wire-dump` is open, which is the one case where the user is holding
the transcript that could confirm or clear it. Naming a suspect nobody can check would be a confession,
not a diagnosis.

**Where the verdict cannot be earned: a single file.** Live calibration and the original "warn for any run
far under the per-file ceiling" pull in opposite directions once the expectation is measured rather than
quoted. A folder pull has N connections to compare against the one the probe measured, which is the
comparison the ÷8 rule is about. A single-file drive pull (`get /path/file`, which goes straight to
`transfer::pull` and never reaches `pull_all`) would have to be probed *with itself*: the expectation and
the measurement are then the same stream, so all it could ever say is "this file slowed down", which is a
weaker claim than the one the module makes. It is currently silent there, and the detector's
`in_flight == 1` wording exists for the folder case that genuinely drains to one transferring file — not
as a claim that a lone file is judged. Whether to probe a lone file anyway, on the strength of the
slowing-down signal alone, is **open**.

Uploads measured faster than downloads on the same free account: ~3–3.5 MiB/s sustained per file
(60 MiB of blocks in 20 s; a 4 MiB block in ~1–2 s), despite the membership answer advertising an
`upload_speed_ratio` of 0.3. One block in flight per file is therefore the shipped shape — block
parallelism within a file would buy nothing the measurement has shown to be missing.
- **A put is complete when the drive lists the sent length at the path the bytes landed on.** The
  landing path is the drive's answer, not the caller's wish: on a taken name the drive files the
  arrival under a name it chose and says so in the commit's echoed `path`, and the report follows
  that echo (`renamed`) rather than certifying a replacement that did not happen. Neither the
  commit's `size` (always 0 for files) nor either answer's `md5` (not a content digest for chunked
  files) is allowed to stand in for the listing read.
- **A resume claim is scoped to the upload that made it.** Blocks are accepted under the id their
  upload was opened with, so a manifest carried into a fresh id describes bytes the server has
  already dropped: trusting it alone once committed a file from blocks nobody held (`31355`). A
  block is skipped only where the manifest's digest matches the bytes on disk *and* the drive's
  answer does not ask for it.
- **Endpoint knowledge lives in `wire` only.** A TeraBox path or parameter change touches one module.
- **A stored session must be replayed onto the wire, not merely checked.** `ops::use_session`
  loads the persisted cookies and seeds them into the jar before any authenticated call. Reading a
  session only to assert it exists produced anonymous requests that TeraBox answered
  `errno -6 "user not login"` with HTTP 200 — a success status carrying an auth failure, which is
  why the status check cannot double as the authentication step.
- **A request's recorded headers are the headers it actually sent.** `send()` attaches the same
  Cookie/Referer list it hands to the dump; a transcript describing a request the client did not
  make is worse than no transcript.
- **Secrets never enter logs, progress events, or error payloads.** Redaction covers *response*
  bodies as well as requests: the login response is where a live `ndus` is returned, so a dump that
  scrubbed only the request side would hand out a working session. Scrubbing runs before truncation,
  so a 64 KiB cut can never split a JSON body past the point the scrubber can parse. The cut lands on a
  UTF-8 char boundary (a fixed byte index inside a multi-byte filename would panic); the record is
  built for every response, so this holds even without `--wire-dump`.
- **A pending challenge is not a failure.** It returns through `Ok(LoginStep)` and the process exits
  0, because the resumable path (`login` records, a later `--code` finishes) is the documented
  contract for SSH drops and headless boxes. `auth_pending` is how a non-TTY caller reads what is due.
- **The ops layer is the only public API of `terabox-core`.** CLI, `--json`, MCP, and the desktop
  window bind arguments and format results; none of them may hold logic.
- **The desktop window keeps the workspace rustls-only.** Its renderer is built without the
  renderer's `net` feature (which would pull `native-tls`/OpenSSL); the only subresources it loads
  are data URIs, and the tokio runtime is the app's own. The renderer pin and the one vendored
  upstream fix it carries are owned by the `terabox-ui` module spec.

## Paths

Drive paths are absolute. A slashless argument does not mean "relative to root" — the API matches it
against nothing and returns an empty list, which is indistinguishable from an empty folder. So
`ops::list` normalises the leading slash itself: the CLI cannot be the only face that fixes it,
and `--json` or MCP callers must get the same behaviour as a human typing the argument.

## Exit codes

Owned by the binary, so `TeraBoxError` can grow variants without breaking the contract:
`0` ok · `1` internal/unexpected · `2` usage (clap, the `-r` / `--allow-root` guards, and the account
selectors `NoSuchAccount` / `ProfileExists` — the same class: the command as written does not mean what
it asked for) · `3` `AuthRequired` and `NoActiveAccount` ·
`4` `AuthExpired` · `5` `WrongPassword` · `6` `ChallengeUnresolvable` · `7` `Network` ·
`8` `HttpStatus` · `9` completed with lost files. `9` is not an error case and carries no envelope
contradiction: the report says `ok:true` and lists what failed, because the operation finished and
explained itself — but `0` has to mean every byte asked for arrived, or a script cannot tell a whole
folder from one that came back short. The other direction belongs to `transfers list`, which exits
`0` even when rows are incomplete: an unfinished transfer is a fact about the disk, not a failed
command. A name the destination folder already holds is the same usage class (`TargetExists`, also
`2`): the push as written did not say what should happen to a file that is already there, and the
fix is a flag or a rename, not a retry. `SharePasswordWrong` shares `5` with `WrongPassword` — a
refused secret is one class to a script, whichever door it was offered at. The other share-tier
reasons (`ShareExpired`, `ShareRemoved`, `FileGone`) get codes when their slice lands, not before.
`Cancelled` is `130`, the SIGINT convention: the run was stopped by its caller — Ctrl+C or the
window's Cancel button — not by anything going wrong, and the bytes on disk are kept resumable.
A script branches on it as "asked to stop", never as "something broke".

Rate limiting is `10`, its own number rather than a share of `7`. The retry a throttle asks for is
"wait for the window"; the retry a dead connection asks for is "the link may be better now" — a cron
that treated them as one class would re-run a throttled account as eagerly as it re-runs a failed
fetch, which is how a throttle is earned again. `--json` and MCP carry `"kind":"RateLimited"`.
`10` is only reached when the refusal left nothing to show: a walk stopped mid-way with rows in hand
is a finished command that came back short, and exits `9` with the refusal in its report.

`0` also means **the cache answered and the drive refused**. A refusal that reached the binary with a
servable picture of the folder (or a derivation over the listings on hand) is not the command's
failure: the user got rows, they are labelled with their age and coverage, and the refusal is named
in the same report. `--json` keeps the two apart rather than smoothing this over — `entries` stays
the live answer, which is empty when there was none, and what was served rides in `cached`. A caller
that reads only `entries` sees no rows and must read `cached`/`refusal`/`asked` to know why; that is
the price of never presenting a picture as a fetch, and it is the honest direction to err. The
`0` is thus "answered, and said where the answer came from" — not "the drive agreed".

## Live-confirmed vs still assumed

Confirmed against the real service: `wap/outlogin/login` (one very long line; `templateData` must be
read by matching braces, not first-`{`-to-last-`}`), `passport/getpubkey` (`{code:0,data:{pp1,pp2}}`,
pubkey = AES-128-CBC unwrap), `passport/prelogin` (`code:0,data:{seval,random,timestamp}`, and it
answers `code:0` for an unregistered address too, so it validates nothing), `passport/login`,
`api/list`, `api/quota` (`total`/`used` only), and `rest/2.0/membership/proxy/user?method=query` for the tier (`data.member_info.is_vip`).

Confirmed while building `get`: `api/filemetas?target=["<path>"]&dlink=1&origin=dlna` answers
`info[0].dlink|md5|size`, and that link fetches with the session's UA, cookie and referer — a bare GET
on the signed URL answers `error_code:302`. **`api/list` carries no `dlink` field at all**, which is
why the link is a second call and not a column of the listing. A nonexistent path answers HTTP 200
with `{"errno":12,"info":[{"errno":-9}]}` and no message text, so the per-item code is what maps to
`FileGone`. Range requests are honoured (`206`): a run SIGKILLed mid-transfer resumed from 5.0 MiB and
finished with the same digest as a clean download. Bounded ranges (`bytes=a-b`) are honoured too, and a
file fetched as four spans hashes identically to the same file fetched as one — including after a kill
and a span-manifest resume.

Confirmed while probing the signed mint (`wire::crypto::home_info_sign`, kept as a
standalone reference primitive and live test rather than wired into `ops`): `api/home/info` answers
`data:{username, uk, user_country, loginstate, upload, task_key, task_time, flag, sign1, sign2, sign3,
timestamp}` — `sign1` 40 hex chars, `sign3` 32, `sign2` the RC4 itself as JS source — with **web
params only**. `api/download?uk&fidlist=[<fs_id>]&type=dlink&primaryid=<fs_id>&vip&need_speed=0&sign&timestamp`
then answers `errno 0` with `dlink:[{fs_id, dlink}]` and `file_info:{size, filename}`. A stale or
wrong digest answers **`errno 113`**, desktop dressing answers `errno 2`, and copying the AI page's
`src=cardholder` answers `errno 0` with an **empty** `dlink[]`. Unlike `api/filemetas` (1 RTT,
100-item batching, `FDtAER…` sign, `expires=8h`), this route is only used in the AI export pages,
requires `fs_id`, and issues `FDtAERVCY-`
links with `expires=1h`, so `api/filemetas` remains the sole active drive mint.

Confirmed while building share download: the share's `shareid`/`uk` pair rides **top-level in
`share/list` as `share_id`/`uk`** (`share/init` is a 404 page; the `longurl` form is gone from
today's responses). `share/transfer` accepts the desktop client's own form
shape — `scene=purchased_list`, `async=1`, `ondup=newcopy`, `shareid`, `from`, `fsidlist`, `path` —
and *only* that shape: leaner bodies earn `errno -6`. **Share write endpoints then refuse every
session a CLI can hold with `errno 400810/400310 "need verify_v2"`** — live-confirmed against the
passport session, the user's real browser session including its HttpOnly `ndus`, both regional
hosts, page-visit cookie orders, and both share-signing schemes (the `shorturlinfo` sign and the
`home/info`-RC4 sign). A free account's download button is refused by the web itself, which points
at the desktop app. Hence `ShareVerifyRequired` names the wall, and the workaround the hint gives
(save in the app, then `terabox get` from the drive) rides the fully-confirmed drive path.
(**Superseded the same day** — the "attestation" turned out to be reproducible request dressing;
see the share-write breakthrough two paragraphs down. The errnos and refusals above were real;
what was missing was the desktop common-param set, not an unreproducible secret.)

Confirmed while wiring the anti-bot challenge: the server's "dragdrop" puzzle is plain HTTP and
solvable headlessly. `GET captcha/getslide?type=dragdrop` answers `{challenge_id, master_image,
tile_image, tile_x, tile_y, master_width, …}` with both images as base64 data URLs (master JPEG,
tile alpha-masked PNG); the gap is found by masked template matching (per-channel NCC + a Sobel
edge-ring score, z-summed over the full offset field — luminance-only NCC picks look-alikes and
fails); `POST captcha/checkslide` with `challenge_id, delta_x, delta_y` (image-pixel displacement,
urlencoded accepted like the page's multipart) answers `{errno:0,data:{capt_token, expire}}` and
sets the `captcha_ticket` cookie (30 min, IP-bound). `errno 2` consumes the challenge (fetch fresh),
`errno 460` is the rate limit (`data.antimainExpireSecond`). The endpoints need no auth or cookies
and answer on `www.terabox.com` and `www.1024terabox.com` alike. **This unlocks login:**
`passport/login` answers `errno 460030 "dragdrop"` with a `request_id_string`; solving bound to that
id and replaying the identical login turns it into `code 0` and a session cookie (live-confirmed
end to end). **It does not unlock share writes** — that wall is a different lock, opened below.

Confirmed while reproducing the desktop's own save request: the share-write gate is *request
dressing*, not a native secret and not the captcha. `share/transfer` refused every web-style
session with `errno 400810 "need verify_v2"` and accepts the **identical** request once the
desktop client's common params ride the query: `clienttype=35`, `channel=Linux_<krel>_Uniyunguanjia_netdisk_00000000`,
`version=1.49.5.183`, a **self-minted** `devuid` (the server never checks registration — a
mutated, never-seen id passes too), a fresh base64 `logid` (`"<unix_ts>,<rand>"`) per call,
`vip=0`, `lang=en` — alongside the desktop UA (`terabox;1.49.5.183;PC;PC-Linux;<krel>;Terabox;WindowsTeraBox`)
and the `ndus` cookie. All fields go in the query with an empty body. These values are reproduced
over plain HTTP alone.
Live-confirmed full chain: `share/transfer` `errno 0` (response carries the new file's `fs_id`
and full meta) → `api/filemetas?target=[…]&dlink=1&origin=dlna` → GET dlink → 200, real bytes.

Server rules found the hard way, all now handled in code:
- **Subdirectory `share/list` needs the desktop params too**: web-style params answer
  `errno 4000020` on `dir=` listings (root listings tolerate them). A refused listing parses as
  "no entries", so this once silently saved an entire tree as an empty folder — every nonzero
  `share/list` errno now raises (`list_refusal`).
- **The transfer destination must exist**: a missing dir answers a bare `errno 2`, so
  `api/create?a=commit` (form `path/isdir=1/size=0/method=post`; `-8`=exists) runs first.
- **Free accounts save ≤20 files per request** (`quantity_limit`; over it → `errno 120`
  top-level or per item). Every transfer answer *announces* the account's real allowance, so
  batch size starts at the free 20 and follows the announcement — premium accounts' larger
  limits need no configuration — and a quota refusal shrinks the batch (to a smaller
  announcement, else by half, boundedly) and retries the same range. A 645-file folder went
  as 33 free-tier batches, all `errno 0`.
- **A pull that fails at the transport level re-mints its link and retries once**, resuming
  from the `.part` (drive route: `filemetas` again; share route: `share/download` again,
  sign refreshing itself). Live precedent: one CDN edge (`kul-ddata.terabox.com`) timed out
  on every connection while a freshly minted link for the same file landed elsewhere and
  downloaded at full speed. Understood refusals (API errnos, 400s) never retry — a fresh
  link cannot fix a request the server rejected.
- **Every hang is budgeted, because a hang cannot retry itself**: reqwest waits forever by
  default, and a 2410-file run once froze at `2409/2410 · 0 B/s` when an edge went silent
  without closing. The client now carries a 15 s connect timeout, a 30 s whole-request bound
  on API calls, and — downloads being exempt from any whole-body bound — a 60 s per-chunk
  idle watchdog that surfaces silence as `Stalled` (exit 7, transport family). Stalled and
  connect failures ride the same re-mint-and-resume path; a stuck edge now costs a minute
  and a retry instead of the run.
- **`errno 111`** = the async save queue is busy; a bounded backoff retry lands it.
- **`filemetas` target lists are bounded by both item count and URL length**: the backend enforces a
  100-item per-request cap (`100` targets answer `errno 0`, `101` answer `{"errno":3}` with no
  `info` — live-confirmed), and because `target` rides in the GET query, 200 paths (~15 KB URL)
  draw an HTML `414` while 100 short paths (~7.9 KB URL) succeed. Every batched `filemetas` call
  (link pages, share fs_id resolution, and staged-existence checks alike) is capped at both 100
  items and ~6 KB of encoded target. For drive folder pulls (`drive::walk_into`), files already
  present as regular files on local disk (unless `--force`) are skipped before `filemetas`, and a
  collapsed `errno 12` `page_links` batch is bisected so one missing file never costs its healthy
  siblings; transient batch errors retry boundedly.
- **Share-saved files carry a wrong md5 in their drive record**: a downloaded file matched the
  record's size exactly, re-downloaded byte-identically, decoded as a valid JPEG — and hashed
  to something other than the recorded md5 (live-confirmed, every file of a 645-file share).
  The cause is confirmed (2026-11-27): the save inherits the sharer's creation record, and a
  14,158,443-byte share-saved JPEG's recorded md5 was exactly `md5(JSON.stringify(block_list))`
  over 4 MiB blocks of the served bytes — the sharer uploaded chunked, so every file past 4 MiB
  carries the derived digest, not the content's.
  The size check is the real integrity gate on this route; the digest note transfer emits is
  honest, not a symptom.
  To the same end, `api/recycle/list` (`dir=/`, `num<=100`, `page` 1-based, `order=time`, `desc=1`)
  is live-confirmed for listing the recycle bin (note the live quirk: `total` is always `0`, so
  pagination terminates on short/empty/stuck pages), and `share/teratransfer/sharelist` (`page`,
  `page_size`) is live-confirmed for listing created share links (note `/share/record` answers a 404
  HTML page; payload is nested inside `data` with `Total` and `share_list`). Write endpoints
  `api/recycle/{restore,delete,clear}` (`bdstoken=""`, `fidlist=[...]` form, `async=1` on
  restore/clear) and `share/cancel` (`bdstoken=""`, `shareid_list=[...]` form) are shape-confirmed.
- `share/pset` (share *creation*) needs no desktop dressing — a plain session creates shares.

`ShareVerifyRequired` is retained for a transfer that is refused *despite* the desktop dressing
(the anti-bot challenge is still answered and replayed first, as the desktop does), but it no
longer describes the normal path: share `get` now resolves → walks the tree → saves in batches
→ pulls from the drive, deleting the staged copy afterward unless `--keep-copy`.

Confirmed while building the direct share route: `share/download` — the web client's own dlink
endpoint — answers per-file signed dlinks for a
desktop-dressed session: query `shareid`, `type=dlink`, `sign`, `timestamp`, `need_speed=0`
plus the desktop common params (the `vip` field carrying the signed-in account's own tier,
best-effort from `membership/proxy/user` and never trusted by the server for entitlements),
body `product=share&uk&fid_list=[<fsid>]&primaryid`. The
`sign`/`timestamp` pair comes from `api/shorturlinfo`, which hands it only to a caller carrying
a `browserid` cookie (live-confirmed: 8/8 with one, ~2-in-5 without); `errno 112` means the pair
expired — refetch and replay — and one sign covers many sequential dlinks. A multi-fid ask
answers a ZIP bundle instead of per-file links (the web's ≤500 MB multi-file download), so the
client asks one file at a time. Dlinks are self-signed, live ~600 s, and fetch with the plain
UA/cookie/referer — no psign. Web-dressed params draw `400310 need verify_v2` for the same
fresh sign: the dressing rule of the transfer gate again. `api/filemanager?opera=delete` is
gated the same way (`450016 "need verify"` web-dressed; desktop-dressed it answers `errno 0`
with a taskid, body under `filelist`, not `target`). Rename and move ride the same endpoint and
dressing (`opera=rename|move`, object-array filelists `{path,newname}` / `{path,dest,newname}`,
`async=2`) — unconfirmed-live, including whether they sit behind the same gate;
acceptance is the bar and the taskid is not polled (the delete convention). A filemanager
`errno -6` is the session and not the dressing: the delete answered `errno 0` with a taskid for a
Korean-named path on the desktop-dressed call, so the refusal maps to `AuthExpired` the way that code
maps everywhere else (see *Errors*). `mkdir` reuses the
upload flow's live-proven `api/create` path but probes existence first on single-target
`filemetas` — the only batch size that endpoint answers honestly — because creating a path that
exists answers `errno 0` *and* files a timestamped twin. Collisions are refused by name before
any write, on every op: the service ignores `ondup=overwrite` (live-confirmed for upload), so a
force flag could not deliver what its name promises. The `?surl=` URL form carries the share
code *without* its leading `1`, which `shorturlinfo` requires — the parser restores it; the
bare value answers `errno 2` and used to pass silently as an empty metadata read. Free-tier
throttling is real but external: past ~4.5 GiB in a day the CDN slows to a trickle and resets
some connections, and a control download outside the client crawls identically.

So share `get` is now direct-first — enumerate the tree, resolve each file's dlink in a window
ahead of demand, stream through the same transfer engine as drive pulls — with the save-to-drive route
kept as the automatic fallback above. Live-confirmed end to end: a single-file share landed in
7.3 s with zero drive writes, and a 645-file folder share streamed straight to disk. A resumed
run checks the local tree before minting anything: the same 645-file share re-run reports all
645 already there in **6 s with zero `share/download` calls** (the same resume cost 5:24 when
every link was still re-minted ahead of the skip), and the gate probe is the first *unfinished*
file, so an all-complete run touches the download endpoint not at all.

Two live findings that shaped the code: passport calls are rejected with a generic `code:6` unless
the bootstrap cookies accompany them, and repeated cookieless attempts escalate to a drag-drop
captcha (`errno 460030`, `errmsg:"dragdrop"`) rather than a password error.

Confirmed while building `put`, on a throwaway account, end to end (27 B through 60 MiB, a killed
run, a folder tree): the upload flow is `rest/2.0/pcs/file?method=locateupload` → `api/precreate`
(`rtype=1&autoinit=1&target_path=…`, the file's block digests; answer: `uploadid` and the blocks
still wanted) → per-block `POST rest/2.0/pcs/superfile2` to the *located host* (web params,
multipart field `file`, `uploadid`/`partseq`) → `POST api/create?a=commit&rtype=1` keyed by
`path`+`size`+`block_list`+`target_path`+`local_mtime`. The API host itself answers any request
carrying a file body with a front-end `405` — `api/upload` and `superfile2` on `www.terabox.com`
alike — so the located host is not an optimisation. Block POSTs are web-dressed and JSON drive
writes desktop-dressed: the block endpoint answers `400 31023 "param error"` to the desktop set,
and the precreate answer spells the wanted blocks as positions (`block_list: [0, 1]`) under web
 dressing and as digests under the desktop one. The commit answer reports `size: 0` for a filed
file and a non-hex string for its `md5` — the listing read is the only trustworthy check, and it
reports the *content* digest for one-block files but `md5(JSON.stringify(block_list))` for chunked
ones: four files across 1, 2 and 3 blocks derive to the drive's value, and the same 4.4 MB of bytes
carried two different values depending on whether the entry came from a chunked upload or an
instant `/api/rapidupload` claim. The field is a creation record, so length gates completion and the
digest is reported only — `verify` predicts the block-list record from the digests the commit actually
sent and names the form (`digest`) rather than leaving a mismatch unexplained. Block
acceptance is scoped to the issued `uploadid`: committing digests accepted under an id the drive no
longer ties to the upload answers `31355 "pcs service failed"`. And the replace a user asks for
does not exist: `ondup=overwrite` is accepted on the open and the commit and changes nothing — a
colliding arrival is filed under a generated name (`hello_20261113_132134.txt`) echoed in the
commit's `path`, while the old occupant sits on; `--force` therefore means *keep both and say where
the bytes went*, and `Newcopy` is never sent so the default request stays the exact shape probed
good. Folder creation tolerates the folder that exists (`errno -8` counts as success, live-confirmed
on the share route), and a push walks the destination chain shallowest-first — whether one
`api/create` would make a whole missing chain has not been probed, so the client never asks it to.

Confirmed while building search: `api/search` answers a freq-control refusal as **`errno 31034`
inside an HTTP `200`** (live, after a burst of pages), so a client that only reads refusals from
error statuses will never see the throttle it was given. No `Retry-After` and no expiry figure ride
it; the captcha endpoints are the ones that name a window (`data.antimainExpireSecond` with
`errno 460`).

**How long that window lasts, measured.** A whole-drive folders-only search closed it, and a probe
run afterwards timed the close: refused at +32 s and +51 s after the first refusal, answering at
+65 s and still answering at +83 s and +101 s. So a window is tens of seconds — not the 7 s a
per-request schedule can cover — and while it is closed *every* search ask is refused, single page or
30, which is why the refusal arrives on the first page of the next command rather than mid-walk. The
one figure the client cannot claim is the window's *start*: the probe measured it from the first
refusal it saw, and the burst that closed the window was the command before.

**The read cache's figures are ours, not the server's — and that is the point of writing them down.**
Nothing in `api/*` tells a client how long a folder picture stays a fair one, so `cache::FRESH_MAX`
(10 min, the span in which coming back to a folder means the folder you just looked at, and the span
another device's change can go unseen), `cache::SERVABLE_MAX` (30 d) and `cache::CEILING_BYTES`
(16 MiB, sized for a whole-drive browse) are judgement calls against a human, not measurements of a
service. The one measured fact nearby is the freq-control window above, and it argues *for* the
tiers rather than fixing them: a window that outlasts 7 s of waiting and about a minute of patience
is long enough that a picture on hand is the only answer available, and short enough that ten minutes
is the honest bound on how stale it can be. What a wrong figure would cost is an answer labelled with
its age, so the user — not the client — is the one who decides whether to trust it and re-run with
`--live`. Marked unconfirmed as a set: none of the three has been checked against anyone's usage.

Still unconfirmed: **premium tier behaviour** — `membership/proxy/user` answers `is_vip` for the tier
itself (confirmed above; `/api/quota` carries no vip field under any name probed, which is why the read
is a second endpoint and not the quota call), but no measurement of a premium account's throughput has
ever been taken, so no premium default and no premium verdict exist. `auth status` reports `unknown`
when that membership call fails rather than guessing `free` from a missing flag. Also unconfirmed: the
challenge answer endpoints, and the `code`/`errno` tables beyond the codes observed.
whether `shorturlinfo` reports a share title in a nested field at all — one live share returned no
top-level `title`/`filename`/`server_filename`, and the listing fallback hides the gap rather than
probing further, so a `--wire-dump` of a titled share is what would settle it. On the upload side:
whether any host serves the one-request route at all (both probed spellings answered `405`; the
block route carries small files as one block meanwhile), the free tier's per-file cap (60 MiB went
up; nothing larger probed), and whether `locateupload`'s ~600 s window also bounds how long a
block session stays resumable.

## Absorbing API drift

Endpoint knowledge is compiled into `wire`, and the error mapping there is deliberately provisional:
known text patterns map to typed variants and **every unmapped errno surfaces as
`Server { errno, message }`** rather than being guessed into a variant. A wrong guess stays visible
instead of silently misfiled, and the first live `--wire-dump` is what replaces the table. The one
table that is not a guess is frequency control (`errno 31034`, the lineage's "too fast", observed live
on `api/search` after a burst of pages): a known "not now" is named and waited out by `wire::get_json`
itself, because the refusal is about the account, not about the request, and an op that re-implements
that patience — or, as every op but one did, forgets to — cannot be counted on to report it.

The fix when the nightly shows drift is a patch release, not a config migration: one module, one
commit, one tag. No user-editable endpoint override exists on purpose — it would fork the wire layer
into two code paths and leave half of them untested.

The password-encoding seam is the one open question `wire` cannot answer alone: it is unconfirmed
whether the server demands an RSA-wrapped password, so `session::encode_password`
passes it through, and that single function is where a wrapped form would go.

## Errors

One `thiserror` enum in core names the goal-doc failure kinds: `AuthRequired`, `AuthExpired`,
`WrongPassword`, `ChallengeUnresolvable`, `SharePasswordWrong`, `ShareExpired`, `ShareRemoved`,
`FileGone`, `QuotaExceeded`, `AccountCapReached`, `Network`, `Storage`, `RateLimited`, `Server`,
`Internal`, and the account-selection reasons `NoActiveAccount`, `NoSuchAccount`, `ProfileExists`,
`ConfigFormat`.
`--json` and MCP carry the variant, a message, and the hint that tells the caller what to do next —
serialized straight from the ops types, so machine output cannot drift from the library.

A refusal that the read cache could answer is **not** an error on any face: the ops read paths
(`read_listing`, `read_search`) swallow `RateLimited` only when there were rows to show, and hand the
face a `refusal` beside a `cached` block instead of an `Err`. A caller can therefore still branch on
the typed failure when nothing was served — the variant is not softened, the command is answered.

`Server` means *unmapped* and nothing else, which is why `RateLimited` is a variant rather than a
line of advice inside a `Server` message: an errno the client recognises must never arrive under a
prefix that denies the recognition it got — what one live burst printed was
`unmapped server response (errno 31034): api/search is rate-limited (errno 31034); wait a bit and
retry`, one message arguing with itself. The variant carries the refusing endpoint (derived from the
request path, so no caller can name the wrong one), the code, what the client already spent waiting,
and — where the server names a window, as the challenge endpoints do with
`antimainExpireSecond` — that figure as `retry_after_secs`. The advice that follows a refusal is
written once, in `error::RATE_LIMIT_HINT`, and it carries the measured length of the window: the
hint and a partial answer's second note line read from the same constant, so a face cannot soften
the figure or a future change leave the two disagreeing.

Mapping is the reader's job, not `wire`'s alone: an op that inspects a top-level `errno` itself must
hand it to the same taxonomy, because a refusal that bypasses it arrives as `Server` and loses its
hint, its exit code and its JSON kind with it. What one live delete printed was
`unmapped server response (errno -6): /…: filemanager refused` — the code the client reads as
`user not login` wherever else it meets it (see *Invariants*, on replaying a stored session) — and
the window's **Sign in** action is keyed to the variant, not to the number. `ops::filemanager_refusal` and `ops::probe_refusal` name those codes now,
and every site holding one of those answers calls them. The same bypass had a second consequence:
`filemetas` answers an expired session at the top level with no `info` at all, so a probe that read
only `info[0]` reported `no such drive path` for a folder sitting in the listing — a refusal of the
request is never data about the path. Writes are where this bites hardest, because the listing cache
serves a fresh folder with no request at all: a browse looks healthy on a dead session, and the first
drive write is where the user finds out. An unmapped code keeps its number *and* the server's own
`errmsg` where it names one, so drift is readable from the message before anyone is asked for a
transcript.

## State on disk

| Path | Contents |
|---|---|
| `~/.config/terabox/config.toml` | `active` plus `[accounts.<name>]` — identity, `save_password`, the profile's own `devuid`, its optional `target_dir`/`save_to` — with install-wide `[defaults]` and `[device].devuid` for anonymous share reads. No secrets. The old single-account `[account]` table is rejected as `ConfigFormat`, never rewritten. The only config file the app writes. |
| `~/.config/terabox/defaults.toml`, `/etc/terabox/config.toml` | The two declarative layers: `[defaults].target_dir` and per-profile `target_dir`, and nothing else — an identity, an `active` profile or a `[device]` table in either is refused. Written by an installer (home-manager's `xdg.configFile`, NixOS's `environment.etc`) and read by no writer: the separate name from `config.toml` is what lets a symlinked file survive the CLI rewriting the registry whole. Per-user answers before per-machine, both below the user's file. On Windows the machine layer is `%PROGRAMDATA%\terabox\config.toml`. |
| OS keyring, else `~/.config/terabox/session.json` (`0600`) | `ndus` and friends per account; the password is stored only when the user opts in. |
| `~/.local/state/terabox/transfers/` | `<hash>.part` bytes plus `<hash>.json` (target path, `started_from` — the offset the run began at, not live progress — size, md5, the run's `source` — kind, drive path or ORIGINAL share link, recursive flag, account: the manifest's memory that lets the window offer a one-click resume; absent in pre-source manifests and read as unknown, never guessed — and for a spanned pull the `spans` record that is the only proof of its completeness). `<hash>` is `sha256(target path)[0..12]`, so two targets that share a filename cannot share a partial, and one interrupted run never blocks another. `transfers list` reads exactly these pairs: the age is the
`.part`'s mtime (when the last byte arrived, if the filesystem will say), and a spanned job's byte
figure is the sum of its *finished* spans — the preallocated length is the same number that the
sealing invariant above refuses to trust). |
| `~/.local/state/terabox/uploads/` | `<key>.json` — one manifest per unfinished upload: the upload id its claims belong to, the block size, and the blocks accepted with their digests. `key` is `sha256(abs source path|size|mtime|target drive path)[0..12]`, so a rewritten source cannot resume from bytes it no longer has. Written through a temp file and renamed, because a half-written manifest would read as a corrupt one and the safe reading of corrupt resume state is to re-send everything. Success removes the file, as a sealed download removes its `.part`; these rows are surfaced in `transfers list` and `transfers clean` alongside unfinished downloads. |
| `~/.local/state/terabox/listings.cache` (`0600`) | The read cache: `{"format": 3, "listings": [{account, identity, path, fetched_at, entries}]}`, AES-256-GCM over a random keyring key, base64 in one file. Created `0600` and repaired to `0600` **when the store opens, before the keyring is consulted** — a repair that needed a cipher would leave the file world-readable forever on exactly the headless or secret-service-down machines the rule exists for, and the previous build left it `0644`. On a platform with no portable file mode the ACL of the user profile is what restricts it, and that is a documented limit rather than a claim. `identity` is the email the profile held when the picture was taken: the key's account half is a *name*, and `auth login --as NAME --force` can move that name onto a different account, so a slot whose identity no longer matches is never served and is dropped when the reassignment is seen. Bounded at `cache::CEILING_BYTES` (16 MiB — sized for a whole-drive browse, not for a folder count), evicting the oldest-fetched listings first. `fetched_at` is wall-clock, because a listing has to age across process restarts and an `Instant` cannot. Anything the build cannot parse — an old format, another key, garbage — reads as an **empty** cache, never as a failure: the same rule corrupt resume state follows, where the safe reading is "nothing here". No keyring reachable, no file at all. Removing a profile (`auth logout`) drops its listings with its secrets. |
| `~/.local/state/terabox/challenges/<sha256(email)[0..12]>.json` | A pending verification challenge: kind, server expiry. Keyed by hash so no address appears in a filename. `captcha.png` sits alongside it. |

`TERABOX_NO_KEYRING=1` forces the file backend — a headless troubleshooting hatch that also keeps the
contract tests deterministic on a machine that does have a keyring. The cache honours the same gate in
the other direction: no keyring, no cache file, memory only.

The listing store is rewritten whole on every remembered folder — one encrypted file, no journal — so
`CEILING_BYTES` is also the bound on what a single write costs. That is the trade accepted for a
store that must be readable by two binaries and cannot half-update: a corrupt half-written cache file
would read as empty and lose every listing, where an interrupted whole rewrite leaves the previous
picture intact.

State is keyed by a hash of the **target path**, not of the share, so re-running the same command
finds the same job. Cancellation leaves exactly this state too: it is cooperative — a
`CancellationToken` checked between chunks, blocks and files, with `select!` dropping in-flight
requests — so a cancelled run is a killed run that got to say so, reported as `Cancelled` on every
face. The CLI's first Ctrl+C asks for the stop; the second kills the process outright with the same
130. A share source is always the original link, never a staged copy's path: re-running the link is
what re-stages correctly. The trade-off of the central directory is that a moved or deleted target
orphans its `.part`, and a run the user abandoned leaves bytes on disk until somebody sees them:
`terabox transfers list` shows every incomplete job with its target, the bytes it holds, seconds
since the last byte, and a state word naming what a re-run would do — `resumable`, `will re-fetch`
(longer than the source says the file is), `ready to finish` (every byte present; the next `get`
only renames), `orphaned` (something occupies the target), `unclaimed` (bytes with no manifest).
`terabox transfers clean --older-than <dur>` prunes by age, and two rows survive any cutoff: one
with no readable date, because deleting what you cannot date is how a tool eats a live download;
and `ready to finish`, because those bytes are a download already paid for — `--force` overrides
that judgement and nothing else, and a cutoff of zero is rejected outright since "older than
nothing" includes the transfer running this second.
Nothing is deleted without being named first, and that ordering is a contract, not a courtesy:
clean is two ops calls — decide and print, then delete exactly the printed keys — because one
function that decided and deleted in a pass could only ever report after the fact.

## Testing

- **Unit + contract tests** run in every pipeline: recorded responses replayed against `wire` so
  parse and error-mapping regressions are deterministic and offline.
- **Nightly live test** hits TeraBox with a throwaway account (GitHub Actions secret, one small share
  resolved, listed, downloaded, saved). A red nightly does not block releases: it signals and
  auto-files a GitHub issue carrying the recorded response, which is the artifact a `wire` fix needs.
- **Property tests** on the resume key: the same target path always resolves to the same job id.
- The live API surface is undocumented; every endpoint constant in `wire` is annotated with its
  confirmation status — *the exact request shapes are unconfirmed until the first live capture*.

## Dependencies

`tokio`, `reqwest` + `rustls` (no OpenSSL to chase across distros and cross-compile targets),
`clap` derive, `rmcp` for the MCP server over stdio, `keyring` with a file fallback, `indicatif`
for progress, `thiserror`, `serde`, `tracing`. The transfer engine is written in-tree rather than
built on an existing downloader crate (`grab`, `furl`): resume keyed to target path, typed failure
reasons, and save-to-drive ordering are load-bearing here, and owning ~600 lines is cheaper than
forking someone else's retry semantics.

## Release artifacts

A tag pipeline builds one archive per platform and the `release` job attaches them to the GitHub
Release. Each archive carries both faces — `terabox` and `terabox-ui` — except the static musl one,
which carries the CLI alone. That is not a packaging preference: musl's static libc ships `dlopen`
as an always-fail stub, so a fully static binary cannot load the libraries the window dlopens at
runtime (libwayland and libX11 through winit, EGL, libfontconfig through fontique). A static GUI
would be an artifact that is built but cannot start, and the headless artifact is specified to carry
no GUI toolkit in any case.

The two faces also differ in what they ask of the machine they run on, and that is the boundary the
release notes and README have to respect. `terabox` carries everything it needs — rustls rather than
OpenSSL, no system library beyond libc — and its glibc build resolves nothing outside libc, libm and
libgcc. `terabox-ui` does not: it links `libfontconfig` as a `DT_NEEDED` and dlopens wayland, X11,
xkbcommon and the Vulkan loader, so a glibc archive of it is a Freedesktop-system artifact. On NixOS
and Guix none of those libraries sit in a loader-visible path — the system profile carries no
`libfontconfig.so.1`, and `ld.so.cache` holds nothing — so the downloaded window fails before
`main`. That is why the flake wraps `terabox-ui` with `--prefix LD_LIBRARY_PATH` over its `guiLibs`
and why the NixOS route in the README is the flake rather than the tarball: switching fontconfig to
dlopen would only move the failure from the loader to winit, because the windowing libraries behind
it are missing the same way. The CLI archive, by contrast, runs on NixOS as shipped.

What that leaves is a rule about linking: only the gnu targets have to resolve the GUI's system
libraries at build time, and only they need a target sysroot. `yeslogic-fontconfig-sys` (reached as
terabox-ui → dioxus-native → parley → fontique) asks pkg-config for the *target's* fontconfig and
refuses to answer at all when target ≠ host, which is what killed the aarch64 job. The fix is
Debian multiarch — `libfontconfig1-dev:arm64`, arm64 made an installable architecture first — with
`PKG_CONFIG_ALLOW_CROSS=1` and `PKG_CONFIG_LIBDIR` set to
`/usr/lib/aarch64-linux-gnu/pkgconfig:/usr/share/pkgconfig`. LIBDIR rather than PATH because it
*replaces* the default search directories: a host amd64 `.pc` must not be able to answer for the
target, since it would hand cargo an x86_64 `-L/-l` and fail the link. The second directory is not
decoration — `fontconfig.pc` requires `freetype2`, which requires `bzip2`, whose `.pc` is
architecture-neutral and lives only in `/usr/share/pkgconfig`; a multiarch-only LIBDIR fails the
probe. `RUST_FONTCONFIG_DLOPEN=1` is not an alternative: fontique dispatches its FFI through its own
`fontconfig-dlopen` feature, and the sys crate and that feature must agree, so the env var alone
leaves the binary calling symbols nothing provides.

Windows needs no sysroot either (cargo-xwin carries its own SDK) and macOS never reaches fontconfig
(CoreText), so the musl and aarch64 jobs are the only places this contract is exercised.

## Desktop integration on Linux

The window is a desktop application because the flake says so, not because the archive does:
`packages.terabox-ui` carries `share/applications/terabox-ui.desktop` and
`share/icons/hicolor/scalable/apps/terabox-ui.svg` in its own output. The entry lives in the binary's
package rather than in a package of its own, or in a module, so that every route that puts the window
on PATH also puts it in the start menu — `nix profile install`, `environment.systemPackages`,
`home.packages` — with nothing for the user to configure and no second copy to keep in sync. The
desktop entry is the shape matched here (`Exec=… %U`,
`MimeType=x-scheme-handler/terabox`), so a link the OS already routes to TeraBox
arrives at this window too; `Exec` names the PATH binary rather than the store path, so the entry
outlives the generation that wrote it.

Only the scheme is claimed. `text/uri-list` and `https://*.terabox.com` are left out on purpose:
taking those would make this window a candidate handler for every link a browser opens, which is a
different decision than "the app the OS already routes TeraBox links to". And because the scheme's
own payloads are app routes, a `terabox://` token is read only when it carries a share
link or a `terabox://transfer/?browserid=…&seq=…` web-invoker ticket — `terabox-ui-module`,
"Opened by a link, and only once".

Two packaging decisions the code cannot show:

- **`Icon=` is an absolute store path**, beside the themed copy. NixOS rebuilds the hicolor icon
  cache for `environment.systemPackages`; `nix profile install` and home-manager's `home.packages`
  do not, and those are the two routes the README leads people down. A name-only icon would render
  blank exactly where the flake is most used. The cost is that editing the artwork churns one store
  hash inside the `.desktop` file.
- **`StartupWMClass` is the binary name, and it only half works.** Measured on the built package:
  under X11 the window's `WM_CLASS` is argv[0]'s file name, as winit defaults it, so
  `terabox-ui` is right there; on Wayland the app_id is *unset*, because `launch_cfg` downcasts its
  config list to `WindowAttributes` and `Config` alone — this dioxus-native alpha gives no way to
  hand winit a platform-specific app id. Grouping therefore works on X11 and XWayland and falls back
  to whatever else the DE matches on Wayland. A dependency limit, recorded here so nobody re-derives
  it from a screenshot that looks right on one session and wrong on another.

`nixosModules.terabox` and `homeManagerModules.terabox` install the two faces behind
`programs.terabox.cli.enable` and `programs.terabox.gui.enable` and write the declarative download
directories described above — NixOS to `environment.etc."terabox/config.toml"` (0444), home-manager
to `xdg.configFile."terabox/defaults.toml"`. Neither module touches the launcher entry, because the
entry is already in the package it installs. Both modules share `nix/terabox-module.nix` so the two
installers cannot disagree about what a setting means, and each takes the flake's own packages
through `_module.args`, so a host on a different nixpkgs still runs this repo's locked build;
`programs.terabox.{cli,gui}.package` is the override. `nix/module-check.nix` evaluates the installers
against stub option sets and asserts the two destination paths, because those paths *are* the
contract with `Paths::system_config_file` and `Paths::defaults_file` — a rename on one side with no
test across the seam would just be a config that stopped being read.


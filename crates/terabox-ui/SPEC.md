---
id: terabox-ui-module
type: module-design
status: draft
title: terabox-ui — the desktop window
parent: terabox-rs-architecture
depends-on: [terabox-rs-architecture]
---

## Responsibility

A native desktop window over the ops layer — the fourth face beside the human CLI, `--json`, and
MCP (see `terabox-rs-architecture`). It renders four views — Drive, Share link, Transfers, Accounts —
and owns nothing the service decides: every capability is a `terabox_core::ops` call, every guard
(`delete_guard`, the folder/root rules) runs through the same public function the CLI uses.

## Boundary

- **Owns:** the window and its launch config, the view components and their draft state, the shared
  signal store (`state::App`), the progress-stream bridge, formatting for display (`fmt`), the
  design system (`assets/app.css`, bundled fonts), and what a start means — the link its argument
  carries and whether another window already owns the desktop (`link`, `instance`).
- **Does not own:** wire, session, transfer, upload, drive, or share logic — all in core. `opsx`
  binds arguments and renders outcomes; it makes no decision about the service. A capability that is
  not on the ops layer cannot appear here, by construction.

## Renderer pin and the vendored fix

The renderer is `dioxus-native =0.8.0-alpha.3`, which pins `blitz-dom =0.3.0-beta.4`. That beta
disagrees with the wrapper about nodes that were just dropped. It panics hit-testing a node dropped
since the last resolve — moving the pointer over a window whose DOM just changed (a folder listing
mounting) crashes the app. Reproduced live on a 136-entry folder. And it panics its mutation flush on
a node the wrapper has already deallocated, which killed the window a second or two after boot.

`vendor/blitz-dom` is the pinned beta.4 plus three targeted fixes (combined patch at
`vendor/blitz-dom-hit-test.patch`, `git apply -p1` inside the crate; `vendor/README.md` carries the
per-fix detail and the removal condition):

1. Upstream `f102663` ("Skip nodes dropped since the last resolve during hit testing", PR #1244):
   stops a panic when the pointer moves over a freshly mounted listing.
2. A local hit-test scroll-clip fix: beta.4 grows a scroll container's hit bounds by its scroll
   offset and never clips children to the visible box, so scrolled-out rows stole clicks from the
   toolbar and the multi-select bar. Clipping nodes are now restricted to their laid-out box.
3. A local flush-liveness fix. Dioxus PR #5911 — already inside this pin — makes
   `dioxus-native-dom` deallocate the nodes Dioxus removes, while beta.4's `DocumentMutator::flush`
   still drains `title_node`, `style_nodes` and `form_nodes` and indexes the slab directly, so a
   control mounted and dropped in one batch panicked `invalid SlotMap key used` on the next flush.
   **Required behaviour:** unmounting a form control, a `<title>`, or a `<style>` never takes the
   window down — the dead id's deferred work is skipped, because a dropped node has no title,
   stylesheet, or form owner left to resolve, and every live id in the same batch is still
   processed. Pinned by regression tests in the vendored `mutator.rs`. Neither half of the
   disagreement is wrong, so the fix is vendored rather than pushed into the wrapper; and there is
   nothing to wait for — `dioxus-native 0.8.0-alpha.3` and `blitz-dom 0.3.0-beta.4` are the newest
   published and `blitz@main` still drains unguarded, which also means bumping the pin would not
   have fixed it.

A git-rev patch was rejected: 22 commits past the pin, `stylo_taffy` and the workspace manifest had
drifted, so patching from git would fork the layout stack. `vendor/README.md` carries the removal
condition.

## rustls-only, no webview

The renderer is built with `default-features = false` and **without** its `net` feature: `blitz-net`
enables reqwest `native-tls`, which would drag OpenSSL into a rustls-only workspace. With `net` off,
the `data-uri` feature serves the only subresources the app loads — bundled fonts and captcha images,
both data URIs. The tokio runtime core's reqwest and timers need is the app's own (`main` builds and
enters it before launch), so every dioxus task runs inside the runtime context. This preserves the
workspace invariant that the binary carries no OpenSSL.

Fonts (Space Grotesk display, IBM Plex Sans body, IBM Plex Mono for paths/sizes) are embedded as
base64 data-URI `@font-face` rules, so the app carries its typography rather than relying on system
fonts; system fonts remain the fallback for glyphs the latin subsets do not cover.

## Progress bridge

The run's own future — the `ops.get_with_progress`/`put_with_progress` call — is spawned with
`spawn_forever`, in the root scope, and so are the side effects that must outlive their trigger (a
toast's self-retention timer, the delayed re-list after a delete, the account refresh). Dioxus
`spawn` ties a task to the component scope that calls it and cancels it when that component unmounts
— and every start-click unmounts its own scope in the same tick: the Download/Upload modal closes, or
the view switches to Transfers. A scope-tied spawn therefore kills a transfer before its future is
ever first polled: the card appears and nothing ever moves. Tasks that belong to the mounted view —
listing loads, the sign-in form, a picker awaiting its dialog — stay scope-tied on purpose, so leaving
the view cancels them.

Core emits `progress::Event` on a `Reporter` that is `Send + Sync`; dioxus signals are not `Send`.
The bridge is one tokio unbounded channel: each run's reporter remaps its per-run ids (core restarts
them at 1 every run) onto a process-wide base and sends; a single drain task batches whatever arrived
into one signal write, so a folder of a thousand files is not a thousand re-renders. Speed is measured
from a ~2 s chunk window; an ETA shows only once totals are final (`Planned`/`Done`) — the CLI's
honesty rules, rendered. A 250 ms idle tick decays a stalled row's speed. Cancellation rides the
same bridge: `Event::Cancelled` is remapped like every id-bearing event and retires its row as
`Cancelled` — never `Failed`, which would blame the service for the user's choice. The stop signals
live outside the signal store (a `CancellationToken` is not `PartialEq`): an
`Arc<Mutex<HashMap<op id, token>>>` on `App`, registered before the run's spawn so a Cancel click in
the card's first instant already finds it, retired by `finish_op`. The button only signals — the
engine closes the run through its own `Cancelled` result.

## Drive view display

The listing is display over already-fetched entries: a case-insensitive name filter (cleared on
navigation, kept across a refresh) and clickable Name/Size/Modified sorting — folders first under
every key and direction, session-only state. Both are pure functions, unit-tested without the
renderer. Server search results keep the server's order: they are a different picture, not a
folder to narrow. The Download modal's collapsed Advanced section exposes the CLI's knobs
(concurrency, spans, and for shares keep-copy and the staging folder) over the same `Fetch`
fields; the defaults are the core constants, and the spans hint repeats the measurement honesty
rather than promising speed.

## Transfer lifecycle in the window

The Transfers view completes the loop the CLI leaves to re-running commands: a running op card
offers Cancel; an inventory row whose manifest remembers its source (`Resumable`/`ReadyToFinish`)
offers Resume, which re-runs the original download — a share row re-runs the original link, never
the staged path; and finished pulls offer Open (the file on a Done row, the destination folder on
the card and on history rows, via `RunSummary.local_dest` — pulls only, since a push's destination
is a drive path no local opener can open). Open is `xdg-open`, fire-and-forget, failure a toast.
An old or unclaimed partial offers no Resume: a source nobody recorded is never guessed.

## HiDPI and UI scale

The renderer applies the display's `scale_factor` for crispness; layout size is separate. The whole
design is rem-based, and the root font-size is `16px × scale`, so one multiplier scales everything.
`scale` defaults to 1.25 on HiDPI panels (≥1.25×) and 1.0 otherwise, is user-adjustable from the rail
(0.9–1.6), and persists in `config/terabox/ui.toml` (`prefs`). This is what "respect HiDPI, scale up a
bit" means here: comfortable layout size on a 4K panel, crisp at the native ratio.

## Listing cache

The store is `terabox-core::cache::ListingCache`, **owned by `Ops` rather than built here**, so the
rail's toggle, the CLI's reads and the window's paints meet at one store over one file: a second
instance with its own keys is how `auth switch` used to repaint the previous account's folder.
Keys are `(account, path)` — the account half is the resolved profile, which is what makes a
switch find nothing rather than find someone else's drive.

**Persistence defaults on.** `prefs.cache_listings` starts true; turning it off deletes the
encrypted file, and the keyring gate is unchanged — no keyring reachable, no disk cache at all, since
a picture of the drive never goes to disk in the clear. The file is `0600` on create and repaired to
`0600` when the earlier build left it world-readable.

Paint is tiered, and the tier is core's decision rather than this crate's: a folder listed inside
`cache::FRESH_MAX` (10 min) paints from the store with **no ask made at all**; anything older up to
`cache::SERVABLE_MAX` (30 d) paints while the fresh `ops.list` runs in the background and is replaced
when it lands; past that nothing is painted. Rows always say where they came from — `from cache ·
<age>` — and a refusal the store answered appends core's own refusal sentence over those rows instead
of showing an error card the user could not read an answer from. **The cache is a mirror, not a
substitute:** outside the no-ask tier every painted picture is followed by the live ask and
overwritten by it; what the cache buys is waiting and lockouts, never fewer requests.

Navigation refreshes both ends: the entered folder paints from the store while its fresh listing
loads, and the folder just left is re-listed quietly in the background — the write-through is core's
now, so no face hands the cache an entry, and a failed background refresh changes nothing. Deletes,
renames, moves, uploads and new folders invalidate through core (`delete`/`rename`/`mv`/`put`/`mkdir`
drop the affected folder's picture and its subtree) and re-list after the server's async settle
(immediate + delayed), so a removed row cannot be served from the store afterwards. There is no
timer: refresh is navigation- and mutation-triggered, plus the Refresh button, which **forces** the
ask (`App::refresh_drive_live`) — the one gesture that overrides the no-ask tier. A refresh never
clears the selection; only navigation does.

## Alpha renderer workarounds

Two `rsx!` macro miscompilations in this alpha produce `expected &str, found String`; both are avoided
in the views and must stay avoided until the pin moves:

- An `if`-expression used directly as a **component prop** inside a keyed `for`-loop element
  miscompiles. Hoist it into a `let` before the `rsx!` (e.g. the share tree's caret icon).
- A captured `String` used in **both arms of an `if`** inside an event closure miscompiles. Clone it
  once into a local and use the local twice (e.g. the share tree's expand toggle).

Native checkboxes render as a white box on the dark theme and stroke a zero-width border; the app
draws its own `CheckBox` instead. `text-overflow: ellipsis` and `:focus` styling are unsupported, so
long names clip by overflow (or truncate in `fmt::middle`) and focus is a signal-driven `.focused`
class.

`blitz-dom 0.3.0-beta.4` does not implement `type="password"` masking: `create_text_editor`
(`vendor/blitz-dom/src/layout/construct.rs`) puts the raw `value` string into `parley::PlainEditor`
and `blitz-paint` renders that buffer directly (upstream `linebender/parley#657` and
`DioxusLabs/blitz#482` remain open). `TextInput` masks at the app layer when `password: true` is
set and not revealed: it renders `PASSWORD_MASK_CHAR` (`*`, one byte per scalar so
`PlainEditor::set_text`'s UTF-8 byte-offset cursor clamping stays aligned on mid-field edits for
ASCII passwords) while reconciling `oninput` edits back onto the caller's secret signal via
`apply_masked_edit`, and pairs the field with an inline reveal (`eye` / `eye-off`) toggle button.
Because the DOM value holds only `*` while masked, select-all + copy inside a masked password field
copies the mask characters rather than the secret (avoiding `DioxusLabs/blitz#1501`). Remove the
app-level buffer masking when moving to a `blitz-dom` / `parley` pin that masks `type="password"`
and blocks clipboard copy natively.

A signal created inside `use_hook` panics the first render — *"the hook list is already borrowed"* —
so every `App` field is created in the component body and the hook that boots the client only wires
handles it was given. Found by launching a built package, which is the reason the release build gets
run and not just compiled: nothing in the suite renders the root component.

**Known limitation (benign):** the renderer logs `A path contains NaN, ignoring it` in pairs during
the first seconds after a view mounts. Vello ignores the paths; nothing visible fails to draw (all
four views verified by screenshot). Source not isolated; it is log noise, not a defect. *(Unconfirmed
cause; left as-is rather than vendoring a second speculative patch.)*

## Opened by a link, and only once

The launcher entry hands the window `%U`, so a link clicked in a browser or pasted into a terminal
starts this binary with it. `link::from_args` walks the arguments — the first token that is or
carries a link — widened to every shape core reads: an https share
link in any mirror form, the `?surl=` form, a bare code, a `terabox://` token wrapping one of
those, and a `terabox://transfer/?browserid=…&seq=…` web-invoker ticket emitted by the web page's
Download button. The bare-code branch is gated on shape (a dozen code characters, not a flag)
because core is deliberately generous and takes any slash-free word as a code: without the gate a
mistyped flag value becomes a share that fails on the network. For the same reason, `terabox://`
query parameter unwrapping checks that a decoded query value actually looks like a share URL before
handing it to `ShareRef::parse` — otherwise an opaque query parameter like `browserid=…` would be
accepted as a bare share code and sent to `shorturlinfo`.

- **A `terabox://transfer/?browserid=…&seq=…` ticket starts an invoker download in Transfers.**
  Clicking "Download" on a TeraBox share page in a browser does not pass the share URL in the deep
  link; it queues the selected items server-side and invokes `terabox://transfer/?browserid=<id>&seq=<seq>`.
  The window switches to Transfers (staging the ticket in `App::pending_invoker` if `ops` has not
  finished booting yet) and calls `Ops::get_invoker_with_progress`, which registers the browser token
  against the active account's `devuid` (`api/invoker/register`), fetches the queued payload
  (`api/invoker/ack`), DES-ECB-decrypts `download_share_items` with `"B8ec24ca"` (or reads
  `download_self_items`), enumerates any queued share folders via HMAC-SHA1-signed
  `POST /api/sharedownload`, and pulls the files into the default download directory.
- **A `terabox://` payload with neither a share link nor a transfer ticket is reported, not opened.**
  The other payloads are app routes (`terabox://h5?url=…`,
  `terabox://vipScanAnim`), so the scheme is honoured where it carries a link or transfer ticket and
  answered with a toast where it does not. Treating a route name as a share code would be the more
  generous reading and the more confusing one.
- **One window per desktop.** A second start writes its arguments to a unix socket in the state
  directory (`terabox-ui.sock`) and exits 0 without building a surface: two processes would mean two
  windows, two sessions, two transfer queues. A socket left by a killed window is unlinked and
  rebound, and a socket that answers is handed its arguments and never disowned — the two outcomes
  are told apart by the connect, not by a pid file. The sending half is a blocking `std` socket and
  only the listening half is tokio, because `block_on` inside the runtime `main` already entered is
  the one thing tokio refuses. Windows has no unix socket and no launcher entry, so there every
  activation opens its own window.
- **The hand-off changes no behaviour of its own.** It sets `App::pending_link` and switches to the
  Share view; the view consumes the signal — clears it as it reads it, the `drive_force` pattern —
  and runs the same ask its Open button runs, so reading a share, asking for a password, and the
  error shape live in one place. The effect also waits on `ops`: a link handed over before the client
  has booted must not be dropped by the open path's early return, which would read as a launcher that
  did nothing. Nothing downloaded or saved by a link alone.
- **The receiving window cannot be raised.** dioxus-native 0.8.0-alpha.3 exposes only `set_title` on
  its window context, so a hand-off lands wherever the window happens to be in the stack. This is
  why a native `second-instance` handler restores and focuses and ours does not; the moment the
  pin moves, the fix belongs here.

The artwork exists twice, once as `assets/terabox-ui.svg` for the launcher and once drawn in `rsx!`
for `BrandMark`, with a comment on each pointing at the other. Inline `rsx!` is what the alpha is
known to rasterize — Blitz serializes the subtree for usvg — and an `<img>` data URI would have added
a layout question for no gain. **Confirmed by screenshot** at the sizes the window draws it (48 px in
the rail, 88 px on the boot screen, at 100 % and 125 % UI scale): the gradients render, and the
arrows and the box lid stay legible at the smaller of the two.

## Protected share intake

The Share view takes an optional password beside the link. The typed password rides the link handed
to ops as a `pwd` query param — replacing a stale embedded one, since the parser keeps the first
occurrence — so the listing and the Download modal's pull unlock through the same core
`share/verify` (see `terabox-rs-architecture`); the window holds no verify logic of its own. A blank
field keeps the link's own password, matching core's override semantics.

## Drive search

One input asks the Drive view's two questions, with an explicit **This folder / Whole drive**
segment replacing the two identical unlabeled boxes the first build shipped: folder scope binds
the instant local filter (n-of-m count), drive scope binds the server search (Enter or button)
with a **Folders only** check beside it. Each scope keeps its own typed text; switching to
folder scope clears any on-screen results. Folders-only rides core's walk, so the cap counts
folders, never entries seen. Results reuse the listing's rows and actions — a result is a drive
path, so download/share/delete/rename/move work unchanged — and a file row gains the way to its
containing folder. Navigating, or any drive refresh, clears the search: results are a picture of
one ask, and a stale one must not linger over a changed drive (the listing-cache rule). A capped
answer renders the bound that stopped it, never as the whole truth. Inputs read as inputs: the
field background is lifted off the window background with a stronger border, app-wide. The op
walks up to 30 pages (live-confirmed contract; the server's pagination is unstable, so results
dedupe by path), and empty or capped answers name how many matches were asked — "no folders
among N" is a verified statement about the walk, never about the whole drive.

A throttled search is core's decision, not the window's (see *Throughput and pacing under refusal*
in `architecture.md`): the walk waits and paces itself, and the window shows its existing spinner
for those seconds rather than core's composed wait line. It passes a silent reporter — printing the
sentence would need a status slot no other read uses, and the spinner already says the run is alive.
What the walk does bring back is rendered as what it is: a refusal that stopped the walk mid-way
keeps the rows it paid for and the results header carries core's own sentence with the page it
stopped on (`stopped_by`, `pages`) — never "more matches may remain", which is the caller's bound,
not the server's. A refusal that answered nothing is now two cases: with nothing in the store it is
still the search's own error card with its hint, and with a derivation in hand `read_search` hands
back an *answer* — the derived rows, labelled, with the refusal named — because being locked out is
no longer the same as having nothing to say.

The derivation is painted before the walk finishes, so an ask over a tree the window has listed shows
rows in the time it takes to press Enter. Its header states the store's extent and only the store's
extent — `from N cached folders, <age>`, then either "every folder in this scope is listed here" or
"M folder(s) in this scope were never listed". Coverage comes out of the block's own `holes` count,
never a flag the view passes, and "the whole drive" is a sentence this view is not allowed to say: a
reader who took a two-folder picture for the drive would have been misled by the label, not the data.
A young **and** complete derivation is the one answer that skips the ask — the same 10-minute tier as
the listing — and Refresh forces it asked.

## Verification

Confirmed against the **release** package (`nix build .#packages.x86_64-linux.terabox-ui`) on a
Wayland (niri) session: the entry validates (`desktop-file-validate`, in `makeDesktopItem`'s
`checkPhase`) and installs beside the icon in the same output; one window titled `Tera RS` with the
app_id unset, as recorded above; a second start with a link exits 0 in ~4 ms while the running window
logs the hand-off and opens the link, and still exactly one window exists; a `kill -9`'d window's
socket is taken over by the next start rather than forwarded into a hole.

Confirmed: `cargo build --workspace` and `clippy` clean; all four views render without panic (drive
with a live 136-entry listing at 125% scale, transfers with the real on-disk inventory, accounts with
live profiles and the masked password input + reveal toggle, share hero with the masked password
input + reveal toggle); core/CLI suite green; the scroll-clip and row-spacing fixes verified by
screenshot (toolbar/selection bar clear of rows, spaced rounded rows). Not exercised: live
click-through transfers/sign-in, the Share view's password field against a real protected link, the
New folder/Rename/Move modals, the scoped search input and folders-only toggle, the filter/sort
controls, the Download modal's Advanced section, the Cancel/Resume/Open controls, the navigation
refresh of the left folder, and a real keyring-backed cache write through the window (cache crypto
is unit-tested; the keyring path mirrors the session store's). Recorded as unconfirmed.
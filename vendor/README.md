# Vendored blitz-dom (patched)

`blitz-dom 0.3.0-beta.4` — the exact version `dioxus-native 0.8.0-alpha.3` pins — with three
targeted fixes. The combined patch is kept verbatim at `../blitz-dom-hit-test.patch` (name kept from
the first two fixes; it now touches three files) and applies cleanly to the pristine beta.4 sources
(`git apply -p1` from inside `vendor/blitz-dom`).

1. **Hit-test dropped nodes** — upstream commit
   [`f102663`](https://github.com/DioxusLabs/blitz/commit/f102663b81012a1aa9a30aecf25273348fb52db6)
   ("Skip nodes dropped since the last resolve during hit testing", PR #1244). Without it, moving
   the pointer over a window whose DOM just changed (a folder listing mounting) panics inside
   `blitz-dom` (`node.rs`, `Option::unwrap()` on a dropped node). Reproduced live on a 136-entry
   folder. Touches `node.rs` + `layout/paint_tree.rs`.

2. **Hit-test scroll clipping** — a local fix (not yet upstream at this pin). Beta.4 grows a scroll
   container's hit bounds by its scroll offset and never clips children to the visible box, so rows
   scrolled out of view still win clicks in the chrome above/below the container — the drive toolbar
   and the multi-select action bar became unclickable once the list scrolled. The fix restricts
   clipping nodes (`overflow != visible`) to their laid-out box in parent-relative coordinates
   (`node.rs`, `hit_inner`).

3. **Flush of deallocated nodes** — a local fix, still absent from `blitz@main`. Dioxus PR #5911
   ("Drop nodes removed by Dioxus in dioxus-native-dom", merged into the pinned alpha.3) made
   `BlitzBackend::remove`/`replace` call `remove_and_drop_node`, so a node Dioxus removes really is
   deallocated — while beta.4's `DocumentMutator::flush` still drains `title_node`, `style_nodes` and
   `form_nodes` and indexes the slab directly. Anything of those kinds dropped in the same mutation
   batch that mounted it left a freed SlotMap key behind, and the next flush panicked
   `invalid SlotMap key used` (`src/form.rs:38`, `src/mutator.rs`, `src/document.rs`): the desktop
   window died a second or two after boot on a view swap that recycled a button. `flush` now checks
   liveness for each tracked id — the `autofocus` id in the same function already did — and forgets a
   dropped title, so the key it frees cannot later be read as the window title. Skipping a dead node
   loses nothing observable: a dropped node has no title, sheet, or form owner left to resolve, and
   the live ids in the same batch are still processed.

   Neither half is wrong on its own, so the fix belongs here and not in `dioxus-native-dom`: dropping
   removed nodes is exactly what that PR was for. There is also nothing to update to — `dioxus-native
   0.8.0-alpha.3` and `blitz-dom 0.3.0-beta.4` (both 2026-10-16) are the newest published, and blitz's
   `main` is still version 0.3.0-beta.4 with the drain unguarded.

   Regression tests live in `src/mutator.rs`'s `mod test`: the seven tags tracked in `form_nodes`,
   plus the title and style paths, each mounted and dropped inside one batch.

A git-rev patch was rejected: 22 commits past beta.4, `stylo_taffy` and the workspace manifest had
already drifted, so patching `blitz-dom` alone from git would fork the layout stack. Vendoring the
pinned release plus these fixes keeps every other crate at the exact versions the alpha resolved.

**Remove this vendor** when the project moves to a Dioxus release whose pinned blitz contains all
three behaviours: delete `vendor/`, the `[patch.crates-io]` entry in the root `Cargo.toml`, and `./vendor`
from the flake's source fileset.
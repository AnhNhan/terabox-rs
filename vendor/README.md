# Vendored blitz-dom (patched)

`blitz-dom 0.3.0-beta.6` — the exact version `dioxus-native 0.8.0-alpha.4` pins — with two
targeted fixes remaining. The combined patch is kept verbatim at `../blitz-dom-hit-test.patch`
(name kept from the original fixes; it now touches two files) and applies cleanly to the pristine
beta.6 sources (`git apply -p1` from inside `vendor/blitz-dom`).

Upstream `0.3.0-beta.6` absorbed the first original fix (**hit-test dropped nodes**, PR #1244 /
commit [`f102663`](https://github.com/DioxusLabs/blitz/commit/f102663b81012a1aa9a30aecf25273348fb52db6))
in `node.rs` and `layout/paint_tree.rs`, so that hunk is no longer vendored.

1. **Hit-test scroll clipping** — a local fix (still not upstream at beta.6). Upstream checks
   `matches_self` against the scrolled box and clips line boxes, but still hit-tests children of
   `overflow != visible` containers outside the visible box, so rows scrolled out of view still
   win clicks in the chrome above/below the container — the drive toolbar and the multi-select
   action bar became unclickable once the list scrolled. The fix restricts clipping nodes
   (`overflow != visible`) to their laid-out box in parent-relative coordinates (`node.rs`,
   `hit_inner`).

2. **Flush of deallocated nodes** — a local fix (still absent from beta.6). Dioxus PR #5911
   ("Drop nodes removed by Dioxus in dioxus-native-dom") made `BlitzBackend::remove`/`replace` call
   `remove_and_drop_node`, so a node Dioxus removes really is deallocated — while beta.6's
   `DocumentMutator::flush` still drains `title_node`, `style_nodes` and `form_nodes` and indexes
   the slab directly. Anything of those kinds dropped in the same mutation batch that mounted it
   leaves a freed SlotMap key behind, and the next flush panics `invalid SlotMap key used`
   (`src/form.rs`, `src/mutator.rs`, `src/document.rs`). `flush` now checks liveness for each
   tracked id — the `autofocus` id in the same function already did — and forgets a dropped title,
   so the key it frees cannot later be read as the window title. Skipping a dead node loses nothing
   observable: a dropped node has no title, sheet, or form owner left to resolve, and the live ids
   in the same batch are still processed.

   Regression tests live in `src/mutator.rs`'s `mod test`: the seven tags tracked in `form_nodes`,
   plus the title and style paths, each mounted and dropped inside one batch.

**Remove this vendor** when the project moves to a Dioxus release whose pinned blitz contains both
remaining behaviours: delete `vendor/`, the `[patch.crates-io]` entry in the root `Cargo.toml`, and
`./vendor` from the flake's source fileset.
# terabox-rs Workspace Rules

## Build, Format, and Verification
- Run all `cargo` commands inside `nix develop --command` (use `NO_COLOR=1` for `cargo test`).
- Before committing or pushing Rust changes, always verify all three checks pass:
  ```bash
  NO_COLOR=1 nix develop --command bash -c 'cargo fmt --all --check && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings'
  ```
- If formatting fails, run `nix develop --command cargo fmt --all` and re-verify `--check`.
- CI runs `clippy -D warnings` on the workspace MSRV (`1.91`), which can be stricter than the local `nix develop` toolchain (e.g., `clippy::nonminimal_bool` on `!a && !(b && c)`). Prefer hoisted boolean locals and minimal forms like `!(a || b)`.

## UI (`terabox-ui`)
- Follow the Dioxus `0.8.0-alpha.3` rules in `crates/terabox-ui/SPEC.md` (do not create signals inside hooks/effects; hoist `if` expressions used in component props inside `for` loops; avoid bare `match` directly inside `rsx!` `for` loops; do not capture the same `String` in two branches of an `if/else` inside an event closure).
- When decoding local images for thumbnails or previews with `image`, always read `ImageDecoder::orientation()` before `DynamicImage::from_decoder` and apply `apply_orientation(orientation)` (after downscaling to the symmetric thumbnail box).

## Wire & API (`terabox-core`)
- When posting a pre-formatted `k=v&...` body with `reqwest::RequestBuilder::body(String)`, explicitly set `Content-Type: application/x-www-form-urlencoded` (`reqwest` does not set it automatically, and form-parsing endpoints will return `errno: 2` without it).
- Verify new or changed API endpoints live before gating flows on them — an unauthenticated probe with `curl` distinguishes dead paths (`HTTP 404`) from live authenticated endpoints (`HTTP 200` JSON with `errno: -6`).
- When editing any crate's `Cargo.toml` dependencies, always stage and commit the resulting `Cargo.lock` change so CI `--locked` builds do not fail.

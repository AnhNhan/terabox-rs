---
name: release-tag
description: >-
  Use this skill when the user asks to bump the version, cut a release, or push
  a version tag in terabox-rs.
---

# Release Version Bump & Tagging

## Steps

1. Inspect the latest tag (`git tag -l`) and recent commits to choose the next semver version `X.Y.Z` (minor bump for new features, patch bump for fixes).
2. Update `Cargo.toml`:
   - `[workspace.package].version = "X.Y.Z"`
   - `[workspace.dependencies].terabox-core.version = "X.Y.Z"`
3. Update `Cargo.lock` package versions for `terabox`, `terabox-core`, and `terabox-ui` to `"X.Y.Z"`.
4. Verify lockfile consistency:
   ```bash
   NO_COLOR=1 nix develop --command cargo check --workspace --locked
   ```
5. Commit only `Cargo.toml` and `Cargo.lock`:
   ```bash
   git add Cargo.toml Cargo.lock
   git commit -m "Version bump to vX.Y.Z"
   ```
6. Create a lightweight tag and push both `main` and the tag:
   ```bash
   git tag vX.Y.Z
   git push origin main vX.Y.Z
   ```

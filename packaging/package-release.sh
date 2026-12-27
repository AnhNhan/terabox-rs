#!/usr/bin/env bash
# Package release artifacts into dist/ — the portable form of the packaging fragments the
# release pipeline appends to each build. Reads the already-compiled binaries from
# target/$TARGET/release/ and writes archives + per-file .sha256 (and, when DEB_ARCH/RPM_ARCH
# are set, native .deb/.rpm via nfpm). Works on Linux and macOS (sha256sum vs shasum).
#
# Required env:
#   TARGET    the rust triple, or "apple-darwin-universal" for the lipo'd macOS pair
#   TAG       the release tag, e.g. v0.10.2 (artefact names carry it verbatim)
#   BINARIES  space-separated file names as they sit in target/$TARGET/release (a word list)
# Optional env:
#   FORMAT    tar (default) or zip
#   DEB_ARCH  amd64|arm64   — enables the .deb (with RPM_ARCH, the .rpm too)
#   RPM_ARCH  x86_64|aarch64
#   NFPM_VERSION  default 2.48.0
set -euo pipefail

: "${TARGET:?}" "${TAG:?}" "${BINARIES:?}"
FORMAT="${FORMAT:-tar}"
NFPM_VERSION="${NFPM_VERSION:-2.48.0}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
mkdir -p dist

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$@"; else shasum -a 256 "$@"; fi
}

base="terabox-${TAG}-${TARGET}"
if [ "$FORMAT" = zip ]; then
  (cd "target/${TARGET}/release" && zip -q -9 "${ROOT}/dist/${base}.zip" ${BINARIES})
  (cd dist && sha256 "${base}.zip" > "${base}.zip.sha256")
else
  tar -czf "dist/${base}.tar.gz" -C "target/${TARGET}/release" ${BINARIES}
  (cd dist && sha256 "${base}.tar.gz" > "${base}.tar.gz.sha256")
fi

# Native Linux packages from the already-compiled binaries (nfpm needs no rpmbuild/dpkg-shlibdeps,
# so cross-arch packages build cleanly on the x86_64 runner).
if [ -n "${DEB_ARCH:-}" ] && [ -n "${RPM_ARCH:-}" ]; then
  mkdir -p target/pkg .cache/nfpm
  if [ ! -x .cache/nfpm/nfpm ]; then
    curl -fsSL "https://github.com/goreleaser/nfpm/releases/download/v${NFPM_VERSION}/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz" \
      | tar -xz -C .cache/nfpm nfpm
  fi
  cp "target/${TARGET}/release/terabox" "target/${TARGET}/release/terabox-ui" target/pkg/
  VERSION="${TAG#v}" NFPM_ARCH="$DEB_ARCH" .cache/nfpm/nfpm package --config packaging/nfpm.yaml \
    --packager deb --target "dist/terabox-${TAG}-${DEB_ARCH}.deb"
  VERSION="${TAG#v}" NFPM_ARCH="$DEB_ARCH" .cache/nfpm/nfpm package --config packaging/nfpm.yaml \
    --packager rpm --target "dist/terabox-${TAG}-${RPM_ARCH}.rpm"
  (cd dist && sha256 "terabox-${TAG}-${DEB_ARCH}.deb" > "terabox-${TAG}-${DEB_ARCH}.deb.sha256" \
    && sha256 "terabox-${TAG}-${RPM_ARCH}.rpm" > "terabox-${TAG}-${RPM_ARCH}.rpm.sha256")
fi

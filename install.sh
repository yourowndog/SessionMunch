#!/usr/bin/env sh
# Install the SessionMunch CLI binary from GitHub Releases with SHA-256 verification.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/yourowndog/SessionMunch/main/install.sh | sh
#
# Optional environment variables:
#   SESSIONMUNCH_VERSION      Release version without leading "v" (e.g. "0.2.0"). Default: latest
#   SESSIONMUNCH_INSTALL_DIR  Destination directory for the binary. Default: "$HOME/.local/bin"

set -eu

REPO="yourowndog/SessionMunch"
INSTALL_DIR="${SESSIONMUNCH_INSTALL_DIR:-${HOME}/.local/bin}"
VERSION="${SESSIONMUNCH_VERSION:-latest}"

fail() {
  printf 'error: %s\n' "$1" >&2
  exit 1
}

need_cmd() {
  command -v "$1" >/dev/null 2>&1 || fail "required command not found: $1"
}

need_cmd curl
need_cmd tar
need_cmd uname
need_cmd mktemp

OS_RAW="$(uname -s)"
ARCH_RAW="$(uname -m)"

case "$OS_RAW" in
  Linux)  OS="linux" ;;
  Darwin) OS="macos" ;;
  *)      fail "unsupported operating system: ${OS_RAW} (use Windows release zip or build from source)" ;;
esac

case "$ARCH_RAW" in
  x86_64|amd64)   ARCH="x86_64" ;;
  aarch64|arm64)  ARCH="aarch64" ;;
  *)              fail "unsupported architecture: ${ARCH_RAW}" ;;
esac

ARTIFACT="sessionmunch-${OS}-${ARCH}"
TARBALL="${ARTIFACT}.tar.gz"
CHECKSUM="${TARBALL}.sha256"

if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  VERSION_CLEAN="${VERSION#v}"
  BASE_URL="https://github.com/${REPO}/releases/download/v${VERSION_CLEAN}"
fi

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT INT TERM

printf 'Downloading %s from %s...\n' "$TARBALL" "$BASE_URL"
curl -fsSL "${BASE_URL}/${TARBALL}" -o "${TMP_DIR}/${TARBALL}" \
  || fail "failed to download ${BASE_URL}/${TARBALL} (verify the release tag exists)"
curl -fsSL "${BASE_URL}/${CHECKSUM}" -o "${TMP_DIR}/${CHECKSUM}" \
  || fail "failed to download ${BASE_URL}/${CHECKSUM}"

EXPECTED_SHA="$(awk '{print $1}' "${TMP_DIR}/${CHECKSUM}")"
[ -n "$EXPECTED_SHA" ] || fail "empty checksum file: ${CHECKSUM}"

if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL_SHA="$(sha256sum "${TMP_DIR}/${TARBALL}" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL_SHA="$(shasum -a 256 "${TMP_DIR}/${TARBALL}" | awk '{print $1}')"
else
  fail "neither sha256sum nor shasum found; refusing to install unverified archive"
fi

if [ "$ACTUAL_SHA" != "$EXPECTED_SHA" ]; then
  fail "SHA-256 mismatch for ${TARBALL} (expected ${EXPECTED_SHA}, got ${ACTUAL_SHA})"
fi

printf 'Verified SHA-256: %s\n' "$ACTUAL_SHA"

tar -xzf "${TMP_DIR}/${TARBALL}" -C "$TMP_DIR"
[ -f "${TMP_DIR}/sessionmunch" ] || fail "archive did not contain expected sessionmunch binary"

mkdir -p "$INSTALL_DIR"
install -m 755 "${TMP_DIR}/sessionmunch" "${INSTALL_DIR}/sessionmunch"

printf 'Installed sessionmunch to %s/sessionmunch\n' "$INSTALL_DIR"

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    printf '\nNote: %s is not on your PATH. Add it with:\n' "$INSTALL_DIR"
    printf '  export PATH="%s:$PATH"\n' "$INSTALL_DIR"
    ;;
esac

printf '\nNext steps:\n'
printf '  sessionmunch init\n'
printf '  sessionmunch serve --transport http --bind 127.0.0.1:49374\n'

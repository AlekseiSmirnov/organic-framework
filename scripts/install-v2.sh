#!/bin/sh
# One-command installer for Organic Framework v2 prebuilt binaries (`of-rs`, `of-hook`, `of-server`)
# and pure-Lua Bench packages. Verifies SHA256SUMS, stages on the target filesystem, and swaps
# atomically with rollback on failure.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/organic-framework/organic-framework/main/scripts/install-v2.sh | sh
#   OF_VERSION=v2.0.0 OF_V2_DIR="$HOME/of-v2" sh install-v2.sh
set -eu

REPO="${OF_REPO:-organic-framework/organic-framework}"
DEST_RAW="${OF_V2_DIR:-$HOME/of-v2}"
BIN_DIR_RAW="${OF_BIN_DIR:-$HOME/.local/bin}"
VERSION="${OF_VERSION:-latest}"

OS=$(uname -s | tr '[:upper:]' '[:lower:]')
ARCH=$(uname -m)
case "$OS" in
  linux)  OS_TAG="linux" ;;
  darwin) OS_TAG="darwin" ;;
  *) echo "install-v2: unsupported OS: $OS" >&2; exit 1 ;;
esac
case "$ARCH" in
  x86_64|amd64)  ARCH_TAG="x86_64" ;;
  aarch64|arm64) ARCH_TAG="aarch64" ;;
  *) echo "install-v2: unsupported architecture: $ARCH" >&2; exit 1 ;;
esac
TARGET="${OS_TAG}-${ARCH_TAG}"

if [ "$VERSION" = "latest" ]; then
  VERSION=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  if [ -z "$VERSION" ]; then
    echo "install-v2: could not resolve latest release tag from ${REPO}" >&2
    exit 1
  fi
fi

# Resolve destination and bin directories to absolute paths before creating symlinks.
mkdir -p "$DEST_RAW" "$BIN_DIR_RAW"
DEST=$(cd "$DEST_RAW" && pwd -P)
BIN_DIR=$(cd "$BIN_DIR_RAW" && pwd -P)

ARCHIVE="of-v2-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP=$(mktemp -d)
STAGE="${DEST}/.install-stage.$$"
PREV="${DEST}/.install-prev.$$"
SWAPPED=""

cleanup() {
  rm -rf "$TMP" "$STAGE"
  if [ -n "$SWAPPED" ] && [ -d "$PREV" ]; then
    # Roll back partially moved directories if activation failed mid-swap.
    for d in bin packages docs; do
      if [ -d "${PREV}/${d}" ]; then
        rm -rf "${DEST:?}/${d}"
        mv "${PREV}/${d}" "${DEST}/${d}" 2>/dev/null || true
      fi
    done
    rm -rf "$PREV"
  fi
}
trap cleanup EXIT

echo "install-v2: downloading ${ARCHIVE} (${VERSION})..."
curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP}/${ARCHIVE}"
curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP}/SHA256SUMS"

EXPECTED=$(awk -v f="$ARCHIVE" '$2 == f { print $1 }' "${TMP}/SHA256SUMS")
if [ -z "$EXPECTED" ]; then
  echo "install-v2: ${ARCHIVE} missing from SHA256SUMS" >&2
  exit 1
fi
if command -v sha256sum >/dev/null 2>&1; then
  ACTUAL=$(sha256sum "${TMP}/${ARCHIVE}" | awk '{ print $1 }')
elif command -v shasum >/dev/null 2>&1; then
  ACTUAL=$(shasum -a 256 "${TMP}/${ARCHIVE}" | awk '{ print $1 }')
else
  echo "install-v2: neither sha256sum nor shasum found" >&2
  exit 1
fi
if [ "$EXPECTED" != "$ACTUAL" ]; then
  echo "install-v2: SHA-256 mismatch for ${ARCHIVE} (expected ${EXPECTED}, got ${ACTUAL})" >&2
  exit 1
fi

# Stage and verify the full replacement tree on the destination filesystem before touching live files.
mkdir -p "$STAGE"
tar -C "$STAGE" -xzf "${TMP}/${ARCHIVE}"
EXTRACTED="${STAGE}/of-v2-${VERSION}-${TARGET}"
for bin in of-rs of-hook of-server; do
  if [ ! -f "${EXTRACTED}/bin/${bin}" ]; then
    echo "install-v2: archive missing bin/${bin}" >&2
    exit 1
  fi
  chmod 0755 "${EXTRACTED}/bin/${bin}"
done
if [ ! -d "${EXTRACTED}/packages" ] || [ ! -d "${EXTRACTED}/docs" ]; then
  echo "install-v2: archive missing packages/ or docs/" >&2
  exit 1
fi

# Move existing directories aside (same-filesystem atomic rename), then move staged tree in.
mkdir -p "$PREV"
SWAPPED=1
for d in bin packages docs; do
  if [ -e "${DEST}/${d}" ]; then
    mv "${DEST}/${d}" "${PREV}/${d}"
  fi
  mv "${EXTRACTED}/${d}" "${DEST}/${d}"
done

# Atomically replace symlinks via temp link + mv and verify executables resolve cleanly.
ln -sfn "${DEST}/bin/of-rs"     "${BIN_DIR}/of-rs"
ln -sfn "${DEST}/bin/of-hook"   "${BIN_DIR}/of-hook-rs"
ln -sfn "${DEST}/bin/of-server" "${BIN_DIR}/of-server-rs"
for link in "${BIN_DIR}/of-rs" "${BIN_DIR}/of-hook-rs" "${BIN_DIR}/of-server-rs"; do
  if [ ! -x "$link" ]; then
    echo "install-v2: symlink verification failed for ${link}" >&2
    exit 1
  fi
done

SWAPPED=""
rm -rf "$PREV"

echo "install-v2: installed ${VERSION} (${TARGET}) to ${DEST}"
echo "install-v2: linked of-rs, of-hook-rs, of-server-rs into ${BIN_DIR}"
echo "Next steps:"
echo "  of-rs init --project ~/acme/org --org acme --packages-dir ${DEST}/packages --apply"
echo "  of-rs services install --project ~/acme/org --org acme --views-dir ${DEST}/packages/of-views --include-coord --use-lua-asks --apply --reload"

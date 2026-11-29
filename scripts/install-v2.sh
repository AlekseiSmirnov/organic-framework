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
case "$TARGET" in
  linux-x86_64|linux-aarch64|darwin-aarch64) ;;
  *) echo "install-v2: no prebuilt release binary for ${TARGET} (supported: linux-x86_64, linux-aarch64, darwin-aarch64)" >&2; exit 1 ;;
esac

if [ "$VERSION" = "latest" ]; then
  RELEASE_JSON=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest") || {
    echo "install-v2: failed to query latest release metadata from ${REPO}" >&2
    exit 1
  }
  VERSION=$(printf '%s\n' "$RELEASE_JSON" \
    | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n 1)
  if [ -z "$VERSION" ]; then
    echo "install-v2: could not resolve latest release tag from ${REPO}" >&2
    exit 1
  fi
  EXPECTED_ASSET="of-v2-${VERSION}-${TARGET}.tar.gz"
  if ! printf '%s\n' "$RELEASE_JSON" | grep -Fq "\"${EXPECTED_ASSET}\""; then
    echo "install-v2: latest release '${VERSION}' of ${REPO} does not publish v2 asset '${EXPECTED_ASSET}'." >&2
    echo "install-v2: pass an explicit v2 release tag (for example: OF_VERSION=v2.0.0) or inspect https://github.com/${REPO}/releases" >&2
    exit 1
  fi
fi

# Resolve destination and bin directories to absolute paths before creating symlinks.
mkdir -p "$DEST_RAW" "$BIN_DIR_RAW"
DEST=$(CDPATH= cd "$DEST_RAW" && pwd -P)
BIN_DIR=$(CDPATH= cd "$BIN_DIR_RAW" && pwd -P)

ARCHIVE="of-v2-${VERSION}-${TARGET}.tar.gz"
BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"

TMP=$(mktemp -d "${TMPDIR:-/tmp}/of-v2-install.XXXXXX")
STAGE="${DEST}/.install-stage.$$"
PREV="${DEST}/.install-prev.$$"
LINK_BACKUP="${BIN_DIR}/.install-links-prev.$$"
SWAPPED=""
MOVED_DIRS=""
LINKED_NAMES=""

cleanup() {
  rm -rf "$TMP" "$STAGE"
  if [ -n "$SWAPPED" ]; then
    ROLLBACK_FAILED=0
    # Roll back any modified symlinks in BIN_DIR first.
    for name in $LINKED_NAMES; do
      rm -f "${BIN_DIR:?}/${name}.tmp.$$" 2>/dev/null || true
      if [ -e "${LINK_BACKUP}/${name}" ] || [ -L "${LINK_BACKUP}/${name}" ]; then
        if ! mv -f "${LINK_BACKUP}/${name}" "${BIN_DIR}/${name}"; then
          echo "install-v2: rollback failed to restore symlink ${BIN_DIR}/${name}" >&2
          ROLLBACK_FAILED=1
        fi
      else
        if ! rm -f "${BIN_DIR:?}/${name}"; then
          echo "install-v2: rollback failed to remove new symlink ${BIN_DIR}/${name}" >&2
          ROLLBACK_FAILED=1
        fi
      fi
    done
    # Roll back moved/newly created directories if activation failed mid-swap.
    for d in $MOVED_DIRS; do
      if [ -e "${DEST}/${d}" ] || [ -L "${DEST}/${d}" ]; then
        if ! rm -rf "${DEST:?}/${d}"; then
          echo "install-v2: rollback failed to remove staged ${DEST}/${d}" >&2
          ROLLBACK_FAILED=1
          continue
        fi
      fi
      if [ -e "${PREV}/${d}" ] || [ -L "${PREV}/${d}" ]; then
        if ! mv "${PREV}/${d}" "${DEST}/${d}"; then
          echo "install-v2: rollback failed to restore ${DEST}/${d} from ${PREV}/${d}" >&2
          ROLLBACK_FAILED=1
        fi
      fi
    done
    if [ "$ROLLBACK_FAILED" = "0" ]; then
      rm -rf "$PREV" "$LINK_BACKUP"
    else
      echo "install-v2: rollback incomplete; preserving backups at ${PREV} and ${LINK_BACKUP}" >&2
    fi
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP

echo "install-v2: downloading ${ARCHIVE} (${VERSION})..."
if ! curl -fsSL "${BASE_URL}/${ARCHIVE}" -o "${TMP}/${ARCHIVE}"; then
  echo "install-v2: failed to download '${ARCHIVE}' for release '${VERSION}' (${BASE_URL}/${ARCHIVE})." >&2
  echo "install-v2: verify '${VERSION}' publishes v2 assets (for example: OF_VERSION=v2.0.0) at https://github.com/${REPO}/releases" >&2
  exit 1
fi
if ! curl -fsSL "${BASE_URL}/SHA256SUMS" -o "${TMP}/SHA256SUMS"; then
  echo "install-v2: failed to download SHA256SUMS for release '${VERSION}'." >&2
  exit 1
fi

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
mkdir -p "$PREV" "$LINK_BACKUP"
SWAPPED=1
for d in bin packages docs scripts; do
  if [ "$d" = "scripts" ] && [ ! -d "${EXTRACTED}/${d}" ]; then
    continue
  fi
  if [ -e "${DEST}/${d}" ] || [ -L "${DEST}/${d}" ]; then
    mv "${DEST}/${d}" "${PREV}/${d}"
  fi
  MOVED_DIRS="${MOVED_DIRS} ${d}"
  mv "${EXTRACTED}/${d}" "${DEST}/${d}"
done

# Back up existing BIN_DIR entry, atomically replace symlink via temp symlink + mv -f, and track for rollback.
atomic_link() {
  src="$1"
  name="$2"
  dst="${BIN_DIR}/${name}"
  tmp_link="${dst}.tmp.$$"
  if [ -L "$dst" ]; then
    old_target=$(readlink "$dst")
    ln -s "$old_target" "${LINK_BACKUP}/${name}"
  elif [ -e "$dst" ]; then
    cp -p "$dst" "${LINK_BACKUP}/${name}"
  fi
  rm -f "$tmp_link"
  ln -s "$src" "$tmp_link"
  LINKED_NAMES="${LINKED_NAMES} ${name}"
  mv -f "$tmp_link" "$dst"
}
atomic_link "${DEST}/bin/of-rs"     "of-rs"
atomic_link "${DEST}/bin/of-hook"   "of-hook-rs"
atomic_link "${DEST}/bin/of-server" "of-server-rs"
for link in "${BIN_DIR}/of-rs" "${BIN_DIR}/of-hook-rs" "${BIN_DIR}/of-server-rs"; do
  if [ ! -x "$link" ]; then
    echo "install-v2: symlink verification failed for ${link}" >&2
    exit 1
  fi
done

SWAPPED=""
rm -rf "$PREV" "$LINK_BACKUP"

echo "install-v2: installed ${VERSION} (${TARGET}) to ${DEST}"
echo "install-v2: linked of-rs, of-hook-rs, of-server-rs into ${BIN_DIR}"
echo "Next steps:"
echo "  of-rs init --project ~/acme/org --org acme --packages-dir ${DEST}/packages --apply"
if [ "$OS_TAG" = "linux" ]; then
  echo "  of-rs services install --project ~/acme/org --org acme --views-dir ${DEST}/packages/of-views --include-coord --apply --reload"
else
  echo "  of-rs up --project ~/acme/org --org acme --bind 127.0.0.1:7429"
fi

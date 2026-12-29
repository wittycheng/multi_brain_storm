#!/usr/bin/env sh
set -eu

REPO="wittycheng/multi_brain_storm"
BIN_NAME="mbs"
INSTALL_DIR="${MBS_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${MBS_VERSION:-latest}"

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command '$1' not found" >&2
    exit 1
  fi
}

need_cmd curl
need_cmd tar
need_cmd uname

OS="$(uname -s)"
ARCH="$(uname -m)"

case "$OS" in
  Darwin)
    case "$ARCH" in
      arm64|aarch64) ARTIFACT="mbs-macos-arm64" ;;
      x86_64|amd64)  ARTIFACT="mbs-macos-x86_64" ;;
      *)
        echo "error: unsupported macOS architecture '$ARCH'. Build from source with: cargo install --git https://github.com/$REPO" >&2
        exit 1
        ;;
    esac
    ;;
  Linux)
    case "$ARCH" in
      x86_64|amd64) ARTIFACT="mbs-linux-x86_64-musl" ;;
      *)
        echo "error: no prebuilt Linux binary for '$ARCH' yet. Build from source with: cargo install --git https://github.com/$REPO" >&2
        exit 1
        ;;
    esac
    ;;
  *)
    echo "error: unsupported OS '$OS'. Build from source with: cargo install --git https://github.com/$REPO" >&2
    exit 1
    ;;
esac

TARBALL="${ARTIFACT}.tar.gz"
if [ "$VERSION" = "latest" ]; then
  BASE_URL="https://github.com/${REPO}/releases/latest/download"
else
  BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
fi

TMPDIR_WORK="$(mktemp -d 2>/dev/null || mktemp -d -t mbs-install)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT INT TERM

echo "Downloading ${TARBALL} (${VERSION})..."
curl -fLsS "${BASE_URL}/${TARBALL}" -o "${TMPDIR_WORK}/${TARBALL}"

# Verify SHA256 if checksum tool and SHA256SUMS.txt are available
if curl -fLsS "${BASE_URL}/SHA256SUMS.txt" -o "${TMPDIR_WORK}/SHA256SUMS.txt" 2>/dev/null; then
  EXPECTED="$(awk -v f="$TARBALL" '$2 == f { print $1 }' "${TMPDIR_WORK}/SHA256SUMS.txt")"
  if [ -n "$EXPECTED" ]; then
    ACTUAL=""
    if command -v sha256sum >/dev/null 2>&1; then
      ACTUAL="$(sha256sum "${TMPDIR_WORK}/${TARBALL}" | awk '{ print $1 }')"
    elif command -v shasum >/dev/null 2>&1; then
      ACTUAL="$(shasum -a 256 "${TMPDIR_WORK}/${TARBALL}" | awk '{ print $1 }')"
    fi
    if [ -n "$ACTUAL" ] && [ "$ACTUAL" != "$EXPECTED" ]; then
      echo "error: SHA256 checksum mismatch for ${TARBALL}" >&2
      echo "  expected: ${EXPECTED}" >&2
      echo "  actual:   ${ACTUAL}" >&2
      exit 1
    fi
  fi
fi

tar -xzf "${TMPDIR_WORK}/${TARBALL}" -C "${TMPDIR_WORK}"
mkdir -p "${INSTALL_DIR}"

# Remove any existing binary first so macOS Apple Silicon does not reuse a stale code-signature cache on the old inode.
rm -f "${INSTALL_DIR}/${BIN_NAME}"
cp "${TMPDIR_WORK}/${ARTIFACT}/${BIN_NAME}" "${INSTALL_DIR}/${BIN_NAME}"
chmod +x "${INSTALL_DIR}/${BIN_NAME}"

echo "Installed ${BIN_NAME} to ${INSTALL_DIR}/${BIN_NAME}"
case ":${PATH}:" in
  *":${INSTALL_DIR}:"*)
    echo "Run \`mbs doctor\` to check available agent CLIs, then \`mbs\` to start."
    ;;
  *)
    echo ""
    echo "Note: ${INSTALL_DIR} is not in your PATH yet. Add it with:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac

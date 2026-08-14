#!/bin/sh
# nitro installer: curl -fsSL https://raw.githubusercontent.com/AnayGarodia/nitro/main/scripts/install.sh | sh
#
# Downloads the latest release tarball for this machine (or $NITRO_VERSION),
# verifies it untars into the two expected binaries, and installs them into
# $NITRO_INSTALL_DIR (default: ~/.local/bin, falling back to ~/.nitro/bin if
# that isn't creatable). POSIX sh, no bash-isms: this runs on whatever /bin/sh
# a fresh CI image or minimal container has.
set -eu

REPO="${NITRO_REPO:-AnayGarodia/nitro}"
VERSION="${NITRO_VERSION:-latest}"

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)   TARGET=x86_64-unknown-linux-gnu ;;
  Darwin-arm64)   TARGET=aarch64-apple-darwin ;;
  Darwin-x86_64)  TARGET=x86_64-apple-darwin ;;
  *)
    echo "nitro: no prebuilt binary for $(uname -s)-$(uname -m)." >&2
    echo "Build from source instead: cargo install --git https://github.com/$REPO nitro-cli nitrod" >&2
    exit 1
    ;;
esac

if [ "$VERSION" = "latest" ]; then
  VERSION=$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest" \
    | grep -m1 '"tag_name"' | cut -d '"' -f 4)
  [ -n "$VERSION" ] || { echo "nitro: could not resolve the latest release tag" >&2; exit 1; }
fi

URL="https://github.com/$REPO/releases/download/$VERSION/nitro-$VERSION-$TARGET.tar.gz"
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

echo "Downloading nitro $VERSION ($TARGET)..."
curl -fsSL -o "$TMP/nitro.tar.gz" "$URL"
tar -C "$TMP" -xzf "$TMP/nitro.tar.gz"
[ -f "$TMP/nitro" ] && [ -f "$TMP/nitrod" ] || {
  echo "nitro: release tarball did not contain the expected nitro + nitrod binaries" >&2
  exit 1
}

INSTALL_DIR="${NITRO_INSTALL_DIR:-$HOME/.local/bin}"
mkdir -p "$INSTALL_DIR" 2>/dev/null || INSTALL_DIR="$HOME/.nitro/bin"
mkdir -p "$INSTALL_DIR"
install -m 755 "$TMP/nitro" "$TMP/nitrod" "$INSTALL_DIR/"

echo "Installed nitro + nitrod to $INSTALL_DIR"
case ":$PATH:" in
  *":$INSTALL_DIR:"*) ;;
  *)
    echo ""
    echo "$INSTALL_DIR is not on your PATH. Add it:"
    echo "  export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac
echo ""
echo "Get started (in a project directory):"
echo "  nitro init    # Claude Code hook + CLAUDE.md block"
echo "  nitro run     # tests impacted by your current changes"

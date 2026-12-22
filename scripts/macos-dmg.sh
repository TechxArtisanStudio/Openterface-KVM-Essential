#!/usr/bin/env bash
# Build an UNSIGNED macOS DMG for local testing / internal distribution.
#
# The bundled Openterface KVM Essential.app keeps its ad-hoc signature from
# `macos-bundle.sh` (required to launch arm64 code on Apple Silicon and to
# let TCC attribute camera/microphone permissions to the bundle), but the
# DMG itself is NOT signed, NOT notarized and NOT stapled. Users will see
# Gatekeeper's "unidentified developer" prompt on first open.
#
# Usage:
#   scripts/macos-dmg.sh [debug|release]
#
# Output:
#   dist/Openterface-KVM-Essential-<version>-macos-<arch>.dmg
#
# Environment:
#   OPENTERFACE_KVM_ESSENTIAL_DIST_DIR   override the output directory (default: <repo>/dist)

set -euo pipefail

PROFILE="${1:-release}"
case "$PROFILE" in
    debug|release) ;;
    *)
        echo "usage: $0 [debug|release]" >&2
        exit 2
        ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"

echo "==> Building $PROFILE app bundle (ad-hoc signed)"
bash "$ROOT/scripts/macos-bundle.sh" "$PROFILE"

APP="$ROOT/target/Openterface KVM Essential.app"
if [ ! -d "$APP" ]; then
    echo "missing app bundle: $APP" >&2
    exit 1
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
if [ -z "$VERSION" ]; then
    VERSION="0.1.0"
fi
ARCH="$(uname -m)"
DIST_DIR="${OPENTERFACE_KVM_ESSENTIAL_DIST_DIR:-$ROOT/dist}"
DMG="$DIST_DIR/Openterface-KVM-Essential-${VERSION}-macos-${ARCH}.dmg"

# Validate the bundle before packing (ad-hoc signature + icon).
if command -v codesign >/dev/null 2>&1; then
    codesign --verify --deep --strict "$APP"
fi
if [ ! -f "$APP/Contents/Resources/AppIcon.icns" ]; then
    echo "missing app icon in bundle: $APP/Contents/Resources/AppIcon.icns" >&2
    exit 1
fi

STAGING="$(mktemp -d "${TMPDIR:-/tmp}/openterface-dmg.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT

# Keep the bundle's resource forks / metadata intact.
ditto "$APP" "$STAGING/Openterface KVM Essential.app"
ln -s /Applications "$STAGING/Applications"

mkdir -p "$DIST_DIR"
rm -f "$DMG"
echo "==> Creating unsigned DMG: $DMG"
hdiutil create \
    -volname "Openterface KVM Essential" \
    -srcfolder "$STAGING" \
    -fs HFS+ \
    -format UDZO \
    -imagekey zlib-level=9 \
    -ov \
    "$DMG" >/dev/null

hdiutil verify "$DMG" >/dev/null

echo "Built unsigned DMG: $DMG"
echo "  size:     $(stat -f '%z' "$DMG") bytes"
echo "  sha256:   $(shasum -a 256 "$DMG" | awk '{print $1}')"
echo "  signing:  none (DMG is not signed/notarized; app is ad-hoc signed)"
echo "  note:     on first launch run: xattr -dr com.apple.quarantine '/Applications/Openterface KVM Essential.app'"
echo "            (or allow it in System Settings > Privacy & Security)"

#!/usr/bin/env bash
# Build a single-file Flatpak bundle for Openterface KVM Essential.
#
# Usage:
#   scripts/flatpak-package.sh
#
# Output (default dist/linux/):
#   Openterface-KVM-Essential-<version>-linux-<arch>.flatpak
#
# Environment:
#   OPENTERFACE_KVM_ESSENTIAL_DIST_DIR    override the output directory
#   OPENTERFACE_KVM_ESSENTIAL_SKIP_BUILD  set to 1 to reuse target/release/openterface-kvm-essential
#   OPENTERFACE_KVM_ESSENTIAL_FLATPAK_WORK_DIR  override the temporary build directory
#
# Requirements: Rust toolchain from rust-toolchain.toml, flatpak and
# flatpak-builder with org.freedesktop.Platform//25.08 and
# org.freedesktop.Sdk//25.08 installed (see README / CI workflows).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

APP_ID="com.openterface.kvm-essential"
BRANCH="stable"
RUNTIME_VERSION="25.08"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
VERSION="${VERSION:-0.1.0}"
DATE_UTC="$(date -u +%F)"

HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
    x86_64 | amd64) FLATPAK_ARCH="x86_64" ;;
    aarch64 | arm64) FLATPAK_ARCH="aarch64" ;;
    *)
        echo "unsupported architecture: $HOST_ARCH" >&2
        exit 2
        ;;
esac

DIST_DIR="${OPENTERFACE_KVM_ESSENTIAL_DIST_DIR:-$ROOT/dist/linux}"
case "$DIST_DIR" in
    /*) ;;
    *) DIST_DIR="$ROOT/$DIST_DIR" ;;
esac
WORK_DIR="${OPENTERFACE_KVM_ESSENTIAL_FLATPAK_WORK_DIR:-$ROOT/dist/flatpak}"
case "$WORK_DIR" in
    /*) ;;
    *) WORK_DIR="$ROOT/$WORK_DIR" ;;
esac
STAGE_DIR="$WORK_DIR/stage"
BUILD_DIR="$WORK_DIR/build"
REPO_DIR="$WORK_DIR/repo"
STATE_DIR="$WORK_DIR/state"

mkdir -p "$DIST_DIR"

for tool in flatpak flatpak-builder; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "$tool not found (install flatpak and flatpak-builder)" >&2
        exit 1
    fi
done

if ! flatpak info --show-ref "org.freedesktop.Sdk//${RUNTIME_VERSION}" >/dev/null 2>&1; then
    echo "org.freedesktop.Sdk//${RUNTIME_VERSION} is not installed (install it from Flathub)" >&2
    exit 1
fi
if ! flatpak info --show-ref "org.freedesktop.Platform//${RUNTIME_VERSION}" >/dev/null 2>&1; then
    echo "org.freedesktop.Platform//${RUNTIME_VERSION} is not installed (install it from Flathub)" >&2
    exit 1
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
BIN="$TARGET_DIR/release/openterface-kvm-essential"
if [ "${OPENTERFACE_KVM_ESSENTIAL_SKIP_BUILD:-0}" != "1" ] || [ ! -x "$BIN" ]; then
    echo "==> Building release binary"
    cargo build --release --locked --no-default-features -p openterface-kvm-essential-app
fi
if [ ! -x "$BIN" ]; then
    echo "missing release binary: $BIN" >&2
    exit 1
fi

echo "==> Staging Flatpak module sources (version ${VERSION})"
rm -rf "$STAGE_DIR" "$BUILD_DIR" "$REPO_DIR" "$STATE_DIR"
mkdir -p "$STAGE_DIR"

install -m755 "$BIN" "$STAGE_DIR/openterface-kvm-essential"
# Flatpak requires the exported icon and the desktop Icon= key to match the
# app id, so render the shared desktop entry with the Flatpak icon name.
sed -e "s/^Icon=.*/Icon=${APP_ID}/" \
    packaging/linux/com.openterface.kvm-essential.desktop \
    > "$STAGE_DIR/com.openterface.kvm-essential.desktop"
sed -e "s/@VERSION@/${VERSION}/g" -e "s/@DATE@/${DATE_UTC}/g" \
    packaging/linux/com.openterface.kvm-essential.metainfo.xml.in \
    > "$STAGE_DIR/com.openterface.kvm-essential.metainfo.xml"
install -m644 packaging/flatpak/openterface-kvm-essential.png \
    "$STAGE_DIR/openterface-kvm-essential.png"
install -m644 packaging/flatpak/com.openterface.kvm-essential.yml \
    "$STAGE_DIR/com.openterface.kvm-essential.yml"

echo "==> Building Flatpak bundle"
# --disable-rofiles-fuse avoids depending on FUSE in containers/CI runners.
flatpak-builder \
    --force-clean \
    --disable-rofiles-fuse \
    --arch="$FLATPAK_ARCH" \
    --default-branch="$BRANCH" \
    --repo="$REPO_DIR" \
    --state-dir="$STATE_DIR" \
    "$BUILD_DIR" \
    "$STAGE_DIR/com.openterface.kvm-essential.yml"

OUT="$DIST_DIR/Openterface-KVM-Essential-${VERSION}-linux-${FLATPAK_ARCH}.flatpak"
rm -f "$OUT"
echo "==> Exporting single-file bundle"
# --runtime-repo lets flatpak fetch the Freedesktop runtime from Flathub when
# the bundle is installed on a machine that does not have it yet.
flatpak build-bundle \
    --arch="$FLATPAK_ARCH" \
    --runtime-repo="https://flathub.org/repo/flathub.flatpakrepo" \
    "$REPO_DIR" \
    "$OUT" \
    "$APP_ID" \
    "$BRANCH"

rm -rf "$STAGE_DIR" "$BUILD_DIR" "$REPO_DIR" "$STATE_DIR"
echo "    -> $OUT"
ls -lh "$OUT"

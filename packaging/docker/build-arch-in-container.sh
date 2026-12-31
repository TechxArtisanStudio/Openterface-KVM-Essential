#!/usr/bin/env bash
# Runs as root inside the Arch Linux packaging container
# (see packaging/docker/Dockerfile.arch).
set -euo pipefail

OUT_DIR="${OPENTERFACE_KVM_ESSENTIAL_DIST_DIR:-/out}"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' /src/Cargo.toml | head -n1)"
if [ -z "$VERSION" ]; then
    echo "could not read version from /src/Cargo.toml" >&2
    exit 1
fi

BUILD_DIR=/home/builder/archpkg
rm -rf "$BUILD_DIR"
mkdir -p "$BUILD_DIR"

# makepkg forbids hyphens in pkgver; map pre-release suffixes to dots.
PKGVER="$(printf '%s' "$VERSION" | sed 's/-/./g')"

echo "==> Creating source tarball (version ${PKGVER})"
cd /src
# Submodule sources (third_party/Openterface_Core) are part of the checkout.
tar czf "$BUILD_DIR/openterface-kvm-essential-${PKGVER}.tar.gz" \
    --transform "s,^\.,openterface-kvm-essential-${PKGVER}," \
    --exclude='./.git' \
    --exclude='./target' \
    --exclude='./dist' \
    --exclude='./.github' \
    --exclude='./.workbuddy-ai' \
    --exclude='./.docker-cache' \
    .

cp packaging/linux/archlinux/PKGBUILD "$BUILD_DIR/PKGBUILD"
cp packaging/linux/archlinux/openterface-kvm-essential.install "$BUILD_DIR/openterface-kvm-essential.install"
cp packaging/linux/openterface-kvm-essential-udev.rules "$BUILD_DIR/openterface-kvm-essential-udev.rules"
sed -i "s/@VERSION@/${PKGVER}/g" "$BUILD_DIR/PKGBUILD"
chown -R builder:builder "$BUILD_DIR"

echo "==> Running makepkg"
cd "$BUILD_DIR"
sudo -H -u builder makepkg -s --noconfirm --skipchecksums

PKG="$(ls "$BUILD_DIR"/*.pkg.tar.zst | head -n1)"
echo "==> Smoke testing $PKG"
pacman -Qip "$PKG" >/dev/null
pacman -Qlp "$PKG" | grep -F 'usr/bin/openterface-kvm-essential' >/dev/null

VERIFY_DIR="$(mktemp -d)"
trap 'rm -rf "$VERIFY_DIR"' EXIT
bsdtar -xf "$PKG" -C "$VERIFY_DIR"
"$VERIFY_DIR/usr/bin/openterface-kvm-essential" --version
test -f "$VERIFY_DIR/usr/lib/udev/rules.d/99-openterface-kvm-essential.rules"
test -f "$VERIFY_DIR/usr/share/applications/com.openterface.kvm-essential.desktop"

sudo -H -u builder cp -f "$PKG" "$OUT_DIR/"
echo "==> Package ready: $OUT_DIR/$(basename "$PKG")"

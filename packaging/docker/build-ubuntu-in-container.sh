#!/usr/bin/env bash
# Runs inside the Ubuntu 22.04 packaging container
# (see packaging/docker/Dockerfile.ubuntu).
#
# Environment (set by packaging/docker/build-in-docker.sh):
#   CARGO_TARGET_DIR        /build/target (mounted writable cache)
#   OPENTERFACE_KVM_ESSENTIAL_DIST_DIR    /out (mounted from <repo>/dist/linux)
#   OPENTERFACE_KVM_ESSENTIAL_RUN_TESTS   1 to run fmt/clippy/test before packaging
set -euo pipefail

DIST_DIR="${OPENTERFACE_KVM_ESSENTIAL_DIST_DIR:-/out}"
cd /src

echo "==> Toolchain"
rustc --version
cargo --version
clang --version | head -n1
dpkg-deb --version | head -n1
rpm --version
mksquashfs -version | head -n1
echo "==> CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-<unset>} DIST_DIR=${DIST_DIR}"

if [ "${OPENTERFACE_KVM_ESSENTIAL_RUN_TESTS:-0}" = "1" ]; then
    echo "==> Running fmt, clippy and tests"
    cargo fmt --all -- --check
    cargo clippy --workspace --all-targets -- -D warnings
    cargo test --workspace
fi

echo "==> Building .deb, .rpm and .AppImage"
bash scripts/linux-package.sh deb rpm appimage

echo "==> Smoke testing packages"
DEB="$(ls "$DIST_DIR"/openterface-kvm-essential_*_amd64.deb | head -n1)"
RPM="$(ls "$DIST_DIR"/openterface-kvm-essential-*-1.x86_64.rpm | head -n1)"
APPIMAGE="$(ls "$DIST_DIR"/Openterface-KVM-Essential-*-linux-x86_64.AppImage | head -n1)"

dpkg-deb -I "$DEB" >/dev/null
dpkg-deb -c "$DEB" | grep -F 'usr/bin/openterface-kvm-essential' >/dev/null
rpm -qip "$RPM" >/dev/null
rpm -qlp "$RPM" | grep -F '/usr/bin/openterface-kvm-essential' >/dev/null

# Runtime deps are installed in the image, so `dpkg -i` is sufficient here.
# The container runs as the unprivileged builder user; sudo is NOPASSWD.
sudo -n dpkg -i "$DEB" >/dev/null
openterface-kvm-essential --version
test -f /usr/bin/openterface-kvm-essential
test -f /usr/lib/udev/rules.d/99-openterface-kvm-essential.rules
test -f /usr/share/applications/com.openterface.kvm-essential.desktop
test -f /usr/share/metainfo/com.openterface.kvm-essential.metainfo.xml
test -f /usr/share/icons/hicolor/1024x1024/apps/openterface-kvm-essential.png

chmod +x "$APPIMAGE"
"$APPIMAGE" --appimage-extract-and-run --version

echo "==> Packages ready in $DIST_DIR"
ls -lh "$DIST_DIR"

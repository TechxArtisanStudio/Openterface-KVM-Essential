#!/usr/bin/env bash
# Build Linux packages for Openterface KVM Essential: .deb, .rpm and .AppImage.
#
# Usage:
#   scripts/linux-package.sh [deb] [rpm] [appimage]
#   scripts/linux-package.sh                 # build all three
#
# Output (default dist/linux/):
#   openterface-kvm-essential_<version>_<deb-arch>.deb
#   openterface-kvm-essential-<rpm-version>-1.<rpm-arch>.rpm
#   Openterface-KVM-Essential-<version>-linux-<arch>.AppImage
# Note: rpmbuild forbids '-' in Version, so pre-release suffixes are converted
# to '~' (e.g. 0.2.0-preview.1 -> 0.2.0~preview.1) for the RPM package.
#
# Environment:
#   OPENTERFACE_KVM_ESSENTIAL_DIST_DIR    override the output directory
#   OPENTERFACE_KVM_ESSENTIAL_SKIP_BUILD  set to 1 to reuse target/release/openterface-kvm-essential
#   OPENTERFACE_KVM_ESSENTIAL_TARGET_ARCH override the target architecture (e.g. aarch64
#                           when cross-compiling on x86_64); defaults to uname -m
#   OPENTERFACE_KVM_ESSENTIAL_APPIMAGETOOL_URL  custom download URL for appimagetool (tried
#                           before the official GitHub URLs; useful behind mirrors)
#   OPENTERFACE_KVM_ESSENTIAL_APPIMAGE_RUNTIME_URL  custom download URL for the AppImage
#                           type2 runtime (runtime-<arch>)
#
# Requirements: Rust toolchain from rust-toolchain.toml, dpkg-deb (dpkg-dev),
# rpmbuild (rpm), mksquashfs (squashfs-tools) and curl for appimagetool.
# The Arch Linux package is built separately with packaging/linux/archlinux/PKGBUILD.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FORMATS=("$@")
if [ "${#FORMATS[@]}" -eq 0 ]; then
    FORMATS=(deb rpm appimage)
fi

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
VERSION="${VERSION:-0.1.0}"
# rpmbuild rejects '-' in Version; '~' keeps pre-releases ordered before the
# final release (e.g. 0.2.0~preview.1 < 0.2.0). Use sed so the '~' stays
# literal (bash tilde-expands an unquoted '~' in parameter expansion).
RPM_VERSION="$(printf '%s' "$VERSION" | sed 's/-/~/g')"
DATE_UTC="$(date -u +%F)"
HOST_ARCH="$(uname -m)"
case "$HOST_ARCH" in
    x86_64 | amd64) HOST_PKG_ARCH="x86_64" ;;
    aarch64 | arm64) HOST_PKG_ARCH="aarch64" ;;
    *)
        echo "unsupported host architecture: $HOST_ARCH" >&2
        exit 2
        ;;
esac

# The target architecture may differ from the host when cross-compiling.
TARGET_ARCH="${OPENTERFACE_KVM_ESSENTIAL_TARGET_ARCH:-$HOST_ARCH}"
case "$TARGET_ARCH" in
    x86_64 | amd64)
        DEB_ARCH="amd64"
        RPM_ARCH="x86_64"
        APPIMAGE_ARCH="x86_64"
        ;;
    aarch64 | arm64)
        DEB_ARCH="arm64"
        RPM_ARCH="aarch64"
        APPIMAGE_ARCH="aarch64"
        ;;
    *)
        echo "unsupported target architecture: $TARGET_ARCH" >&2
        exit 2
        ;;
esac

DIST_DIR="${OPENTERFACE_KVM_ESSENTIAL_DIST_DIR:-$ROOT/dist/linux}"
case "$DIST_DIR" in
    /*) ;;
    *) DIST_DIR="$ROOT/$DIST_DIR" ;;
esac
WORK_DIR="$DIST_DIR/.work"
STAGE_DIR="$WORK_DIR/stage"
mkdir -p "$DIST_DIR"
rm -rf "$WORK_DIR"
mkdir -p "$STAGE_DIR"
trap 'rm -rf "$WORK_DIR"' EXIT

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

render() {
    sed -e "s/@VERSION@/${VERSION}/g" -e "s/@DATE@/${DATE_UTC}/g" "$1"
}

echo "==> Assembling common staging tree (version ${VERSION})"
install -Dm755 "$BIN" "$STAGE_DIR/usr/bin/openterface-kvm-essential"
install -Dm644 packaging/linux/com.openterface.kvm-essential.desktop \
    "$STAGE_DIR/usr/share/applications/com.openterface.kvm-essential.desktop"
install -Dm644 crates/app/assets/AppIcon.png \
    "$STAGE_DIR/usr/share/icons/hicolor/1024x1024/apps/openterface-kvm-essential.png"
mkdir -p "$STAGE_DIR/usr/share/metainfo"
render packaging/linux/com.openterface.kvm-essential.metainfo.xml.in \
    > "$STAGE_DIR/usr/share/metainfo/com.openterface.kvm-essential.metainfo.xml"
install -Dm644 packaging/linux/openterface-kvm-essential-udev.rules \
    "$STAGE_DIR/usr/lib/udev/rules.d/99-openterface-kvm-essential.rules"
install -Dm644 README.md "$STAGE_DIR/usr/share/doc/openterface-kvm-essential/README.md"

build_deb() {
    echo "==> Building .deb"
    if ! command -v dpkg-deb >/dev/null 2>&1; then
        echo "dpkg-deb not found (install dpkg-dev)" >&2
        return 1
    fi

    local root="$WORK_DIR/deb/openterface-kvm-essential_${VERSION}_${DEB_ARCH}"
    rm -rf "$root"
    mkdir -p "$root/DEBIAN"
    cp -a "$STAGE_DIR/." "$root/"

    sed -e "s/@VERSION@/${VERSION}/g" -e "s/@DEB_ARCH@/${DEB_ARCH}/g" \
        packaging/linux/debian/control.in > "$root/DEBIAN/control"
    install -Dm755 packaging/linux/debian/postinst "$root/DEBIAN/postinst"
    install -Dm755 packaging/linux/debian/postrm "$root/DEBIAN/postrm"

    local out="$DIST_DIR/openterface-kvm-essential_${VERSION}_${DEB_ARCH}.deb"
    rm -f "$out"
    dpkg-deb --root-owner-group -Zxz --build "$root" "$out" >/dev/null
    echo "    -> $out"
}

build_rpm() {
    echo "==> Building .rpm"
    if ! command -v rpmbuild >/dev/null 2>&1; then
        echo "rpmbuild not found (install rpm)" >&2
        return 1
    fi

    local topdir="$WORK_DIR/rpmbuild"
    rm -rf "$topdir"
    mkdir -p "$topdir/BUILD" "$topdir/RPMS" "$topdir/SOURCES" "$topdir/SPECS" "$topdir/SRPMS"

    local spec="$topdir/SPECS/openterface-kvm-essential.spec"
    sed -e "s/@RPM_VERSION@/${RPM_VERSION}/g" \
        packaging/linux/rpm/openterface-kvm-essential.spec.in > "$spec"

    rpmbuild -bb --quiet --target "$RPM_ARCH" \
        --define "_topdir $topdir" \
        --define "stage_dir $STAGE_DIR" \
        --define "__strip /bin/true" \
        "$spec"

    local built
    built="$(find "$topdir/RPMS" -type f -name '*.rpm' | head -n1)"
    if [ -z "$built" ]; then
        echo "rpmbuild produced no package" >&2
        return 1
    fi

    local out="$DIST_DIR/openterface-kvm-essential-${RPM_VERSION}-1.${RPM_ARCH}.rpm"
    rm -f "$out"
    mv "$built" "$out"
    echo "    -> $out"
}

download() {
    local url="$1" dest="$2"
    echo "    downloading $url"
    rm -f "$dest.part"
    if curl -fsSL --connect-timeout 15 --max-time 600 --retry 2 --retry-delay 2 \
        -o "$dest.part" "$url" && [ -s "$dest.part" ]; then
        mv -f "$dest.part" "$dest"
        return 0
    fi
    rm -f "$dest.part"
    return 1
}

fetch_appimagetool() {
    local tool="$1"
    if [ -x "$tool" ]; then
        return 0
    fi

    local urls=()
    if [ -n "${OPENTERFACE_KVM_ESSENTIAL_APPIMAGETOOL_URL:-}" ]; then
        urls+=("$OPENTERFACE_KVM_ESSENTIAL_APPIMAGETOOL_URL")
    fi
    # appimagetool must run natively on the host, even when cross-packaging.
    urls+=(
        "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${HOST_PKG_ARCH}.AppImage"
        "https://github.com/AppImage/AppImageKit/releases/download/continuous/appimagetool-${HOST_PKG_ARCH}.AppImage"
    )

    local url
    for url in "${urls[@]}"; do
        if download "$url" "$tool"; then
            chmod +x "$tool"
            return 0
        fi
    done
    echo "failed to download appimagetool (set OPENTERFACE_KVM_ESSENTIAL_APPIMAGETOOL_URL to a reachable mirror)" >&2
    return 1
}

fetch_appimage_runtime() {
    local runtime="$1"
    if [ -s "$runtime" ]; then
        return 0
    fi
    local url="${OPENTERFACE_KVM_ESSENTIAL_APPIMAGE_RUNTIME_URL:-https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-${APPIMAGE_ARCH}}"
    download "$url" "$runtime" || {
        echo "failed to download AppImage runtime (set OPENTERFACE_KVM_ESSENTIAL_APPIMAGE_RUNTIME_URL to a reachable mirror)" >&2
        return 1
    }
    chmod +x "$runtime"
}

build_appimage() {
    echo "==> Building AppImage"
    local appdir="$WORK_DIR/AppDir"
    rm -rf "$appdir"
    cp -a "$STAGE_DIR" "$appdir"
    install -Dm755 packaging/linux/appimage/AppRun "$appdir/AppRun"
    install -Dm644 packaging/linux/com.openterface.kvm-essential.desktop \
        "$appdir/com.openterface.kvm-essential.desktop"
    install -Dm644 crates/app/assets/AppIcon.png "$appdir/openterface-kvm-essential.png"
    ln -sf openterface-kvm-essential.png "$appdir/.DirIcon"

    local tool="$WORK_DIR/appimagetool-${HOST_PKG_ARCH}.AppImage"
    fetch_appimagetool "$tool"
    local runtime="$WORK_DIR/runtime-${APPIMAGE_ARCH}"
    fetch_appimage_runtime "$runtime"

    local out="$DIST_DIR/Openterface-KVM-Essential-${VERSION}-linux-${APPIMAGE_ARCH}.AppImage"
    rm -f "$out"

    # GitHub runners may lack FUSE; extract the tool and run it from there.
    rm -rf "$WORK_DIR/squashfs-root"
    if (cd "$WORK_DIR" && "$tool" --appimage-extract >/dev/null 2>&1); then
        ARCH="$APPIMAGE_ARCH" "$WORK_DIR/squashfs-root/AppRun" \
            --no-appstream --runtime-file "$runtime" "$appdir" "$out"
    else
        ARCH="$APPIMAGE_ARCH" APPIMAGE_EXTRACT_AND_RUN=1 "$tool" \
            --no-appstream --runtime-file "$runtime" "$appdir" "$out"
    fi
    chmod +x "$out"
    echo "    -> $out"
}

for fmt in "${FORMATS[@]}"; do
    case "$fmt" in
        deb) build_deb ;;
        rpm) build_rpm ;;
        appimage) build_appimage ;;
        *)
            echo "unknown format: $fmt (expected deb, rpm or appimage)" >&2
            exit 2
            ;;
    esac
done

rm -rf "$WORK_DIR"
echo "==> Packages written to $DIST_DIR"
ls -lh "$DIST_DIR"

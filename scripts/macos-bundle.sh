#!/usr/bin/env bash
# Build the `openterface` binary as a minimal macOS .app bundle with an
# Info.plist that declares NSCameraUsageDescription and
# NSMicrophoneUsageDescription.
#
# TCC (camera/microphone permission) tracks the app bundle identity, so
# running the bundled executable lets macOS show the "allow camera access"
# and "allow microphone access" prompts and lets you grant access in System
# Settings > Privacy & Security > Camera / Microphone.
#
# Usage:
#   scripts/macos-bundle.sh [debug|release]
#
# Output:
#   target/Openterface.app
#   target/Openterface.app/Contents/MacOS/openterface
#   target/Openterface.app/Contents/Resources/AppIcon.icns
#
# Run the bundled diagnostics:
#   target/Openterface.app/Contents/MacOS/openterface --video
#   target/Openterface.app/Contents/MacOS/openterface --audio
# Or launch the preview via LaunchServices:
#   open target/Openterface.app --args --preview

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

export PATH="$HOME/.cargo/bin:$PATH"
if [ "$PROFILE" = "release" ]; then
    cargo build --release -p openterface-app
    BIN="$ROOT/target/release/openterface"
else
    cargo build -p openterface-app
    BIN="$ROOT/target/debug/openterface"
fi

APP="$ROOT/target/Openterface.app"
CONTENTS="$APP/Contents"
MACOS_DIR="$CONTENTS/MacOS"
RESOURCES_DIR="$CONTENTS/Resources"

rm -rf "$APP"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
cp "$BIN" "$MACOS_DIR/openterface"
chmod +x "$MACOS_DIR/openterface"

# App icon shared with the macOS (SwiftUI) app: AppIcon.icns is generated with
# `iconutil -c icns` from Openterface_MacOS's AppIcon.appiconset PNGs.
ICON_SRC="$ROOT/crates/app/assets/AppIcon.icns"
if [ ! -f "$ICON_SRC" ]; then
    echo "missing app icon: $ICON_SRC" >&2
    exit 1
fi
cp "$ICON_SRC" "$RESOURCES_DIR/AppIcon.icns"

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -n1)"
if [ -z "$VERSION" ]; then
    VERSION="0.1.0"
fi

cat > "$CONTENTS/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleDisplayName</key>
    <string>Openterface</string>
    <key>CFBundleExecutable</key>
    <string>openterface</string>
    <key>CFBundleIdentifier</key>
    <string>studio.techxartisan.openterface.rust</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundleIconName</key>
    <string>AppIcon</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>Openterface</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>13.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSCameraUsageDescription</key>
    <string>Openterface captures video from the connected KVM device camera to show the target computer screen.</string>
    <key>NSMicrophoneUsageDescription</key>
    <string>Openterface captures audio from the connected KVM device USB audio input and plays it on your speakers.</string>
</dict>
</plist>
PLIST

# Ad-hoc signature so TCC can attribute permissions to this bundle.
if command -v codesign >/dev/null 2>&1; then
    codesign --force --deep --sign - "$APP" >/dev/null
fi

echo "Built $APP"
echo "  binary: $MACOS_DIR/openterface"
echo "  icon:   $RESOURCES_DIR/AppIcon.icns"
echo "  run:    \"$MACOS_DIR/openterface\" --video"
echo "  audio:  \"$MACOS_DIR/openterface\" --audio"
echo "  preview: open \"$APP\" --args --preview"

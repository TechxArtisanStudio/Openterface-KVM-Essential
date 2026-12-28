# Release Workflow Guide

## Overview

The release workflow allows you to create GitHub releases with pre-built packages for all supported platforms.

## How to Use

### 1. Trigger the Workflow

Go to **Actions** tab → Select **"Release"** workflow → Click **"Run workflow"**

### 2. Fill in Parameters

- **Version**: Enter the version number (e.g., `0.1.0-preview`, `0.2.0-alpha`, `1.0.0-beta`)
- **Pre-release**: Check this box if it's a preview/alpha/beta release (default: true)

### 3. Wait for Build

The workflow will:
1. Build packages for all platforms (Linux, Windows, macOS), including the Flatpak bundle
2. Upload artifacts
3. Create a GitHub release with all packages attached

### 4. Download Release

Once complete, go to the **Releases** page to download the packages.

## Supported Platforms

### Linux
- `.deb` - Debian/Ubuntu packages
- `.rpm` - RHEL/Fedora packages
- `.AppImage` - Universal Linux package
- `.flatpak` - Single-file Flatpak bundle (Freedesktop 25.08 runtime from Flathub)
- `.pkg.tar.zst` - Arch Linux package

### Windows
- Portable `.exe` (`*-windows-x64-portable.exe`) - single standalone executable, double-click to run; no installation or extraction required
- Inno Setup installer (`.exe`) - Standard Windows installer

### macOS
- DMG (arm64) - Apple Silicon (M1/M2/M3)
- DMG (x86_64) - Intel Macs

## Version Naming Convention

Recommended version formats:
- Preview: `0.1.0-preview`, `0.1.0-preview.1`
- Alpha: `0.1.0-alpha`, `0.1.0-alpha.1`
- Beta: `0.1.0-beta`, `0.1.0-beta.1`
- RC: `0.1.0-rc.1`, `1.0.0-rc.1`
- Stable: `1.0.0`, `1.1.0`, `2.0.0`

## Notes

- All builds are unsigned (macOS DMGs require manual approval in Security & Privacy)
- The workflow creates a git tag automatically (e.g., `v0.1.0-preview`)
- Release notes are auto-generated with build information
- Artifacts are retained for 30 days in the workflow, permanently in the release

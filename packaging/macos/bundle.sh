#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
DIST_DIR="$ROOT_DIR/dist/macos"
APP_BUNDLE="$DIST_DIR/FluxDesk.app"
DMG_PATH="$DIST_DIR/FluxDesk-macOS-$(uname -m).dmg"

echo "Building FluxDesk release binaries..."
cargo build --release -p fluxdesk-gpui -p fluxdesk-cli

rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS"
mkdir -p "$APP_BUNDLE/Contents/Resources"
mkdir -p "$APP_BUNDLE/Contents/MacOS/runtime/easytier"

cp "$ROOT_DIR/packaging/macos/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
cp "$ROOT_DIR/assets/icons/fluxdesk.icns" "$APP_BUNDLE/Contents/Resources/fluxdesk.icns"
cp "$ROOT_DIR/target/release/fluxdesk-gpui" "$APP_BUNDLE/Contents/MacOS/fluxdesk-gpui"
cp "$ROOT_DIR/target/release/fluxdesk-cli" "$APP_BUNDLE/Contents/MacOS/fluxdesk-cli"

if [[ -n "${EASYTIER_DIR:-}" && -d "$EASYTIER_DIR" ]]; then
  cp "$EASYTIER_DIR/easytier-core" "$APP_BUNDLE/Contents/MacOS/runtime/easytier/"
  cp "$EASYTIER_DIR/easytier-cli" "$APP_BUNDLE/Contents/MacOS/runtime/easytier/"
fi

codesign --force --deep --sign - "$APP_BUNDLE"

rm -f "$DMG_PATH"
hdiutil create -volname "FluxDesk" -srcfolder "$APP_BUNDLE" -ov -format UDZO "$DMG_PATH"
echo "Created $DMG_PATH"

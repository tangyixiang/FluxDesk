#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
DIST_DIR="$ROOT_DIR/dist/macos"
APP_BUNDLE="$DIST_DIR/FluxDesk.app"
DMG_PATH="$DIST_DIR/FluxDesk-macOS-$(uname -m).dmg"
ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements.plist"

# Optional release signing / notarization environment variables:
#   DEVELOPER_ID_APPLICATION="Developer ID Application: Your Name (TEAMID)"
#   APPLE_NOTARY_PROFILE="fluxdesk-notary" (configured via `xcrun notarytool store-credentials`)
SIGN_IDENTITY="${DEVELOPER_ID_APPLICATION:-}"
NOTARY_PROFILE="${APPLE_NOTARY_PROFILE:-}"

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

if [[ -n "$SIGN_IDENTITY" ]]; then
  echo "Signing app bundle with Hardened Runtime ($SIGN_IDENTITY)..."
  # Sign nested sidecar binaries first (inside-out) so Apple notarization passes cleanly.
  if [[ -f "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-core" ]]; then
    codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" \
      "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-core"
  fi
  if [[ -f "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-cli" ]]; then
    codesign --force --options runtime --timestamp --sign "$SIGN_IDENTITY" \
      "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-cli"
  fi
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_IDENTITY" "$APP_BUNDLE/Contents/MacOS/fluxdesk-cli"
  codesign --force --options runtime --timestamp --entitlements "$ENTITLEMENTS" \
    --sign "$SIGN_IDENTITY" "$APP_BUNDLE"
  codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"
else
  echo "DEVELOPER_ID_APPLICATION not set; applying ad-hoc dev signature (TCC resets on rebuild)."
  codesign --force --deep --sign - "$APP_BUNDLE"
fi

rm -f "$DMG_PATH"
hdiutil create -volname "FluxDesk" -srcfolder "$APP_BUNDLE" -ov -format UDZO "$DMG_PATH"

if [[ -n "$SIGN_IDENTITY" ]]; then
  codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG_PATH"
fi

if [[ -n "$SIGN_IDENTITY" && -n "$NOTARY_PROFILE" ]]; then
  echo "Submitting $DMG_PATH for Apple notarization (profile: $NOTARY_PROFILE)..."
  xcrun notarytool submit "$DMG_PATH" --keychain-profile "$NOTARY_PROFILE" --wait
  xcrun stapler staple "$DMG_PATH"
  xcrun stapler validate "$DMG_PATH"
fi

echo "Created $DMG_PATH"

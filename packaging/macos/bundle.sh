#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
DIST_DIR="$ROOT_DIR/dist/macos"
APP_BUNDLE="$DIST_DIR/FluxDesk.app"
DMG_PATH="$DIST_DIR/FluxDesk-macOS-$(uname -m).dmg"
ENTITLEMENTS="$ROOT_DIR/packaging/macos/entitlements.plist"

# Optional signing / notarization environment variables:
#   DEVELOPER_ID_APPLICATION="Developer ID Application: Your Name (TEAMID)" (distribution + notarization)
#   CODESIGN_IDENTITY="FluxDesk Dev" (local self-signed/dev cert so macOS TCC survives rebuilds)
#   APPLE_NOTARY_PROFILE="fluxdesk-notary" (configured via `xcrun notarytool store-credentials`)
SIGN_IDENTITY="${DEVELOPER_ID_APPLICATION:-}"
DEV_SIGN_IDENTITY="${CODESIGN_IDENTITY:-}"
NOTARY_PROFILE="${APPLE_NOTARY_PROFILE:-}"

if [[ -z "${LIBOPUS_LIB_DIR:-}" && -z "${OPUS_LIB_DIR:-}" ]]; then
  if command -v brew >/dev/null 2>&1; then
    BREW_OPUS_PREFIX="$(brew --prefix opus 2>/dev/null || true)"
    if [[ -n "$BREW_OPUS_PREFIX" && -f "$BREW_OPUS_PREFIX/lib/libopus.a" ]]; then
      export LIBOPUS_LIB_DIR="$BREW_OPUS_PREFIX/lib"
      export LIBOPUS_STATIC="${LIBOPUS_STATIC:-1}"
      export LIBOPUS_NO_PKG="${LIBOPUS_NO_PKG:-1}"
      echo "Using static libopus from $LIBOPUS_LIB_DIR"
    fi
  fi
fi

echo "Building FluxDesk release binaries..."
cargo build --release -p fluxdesk-gpui -p fluxdesk-cli

rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS"
mkdir -p "$APP_BUNDLE/Contents/Resources"
mkdir -p "$APP_BUNDLE/Contents/MacOS/runtime/easytier"

cp "$ROOT_DIR/packaging/macos/Info.plist" "$APP_BUNDLE/Contents/Info.plist"
cp "$ROOT_DIR/assets/icons/fluxdesk.icns" "$APP_BUNDLE/Contents/Resources/fluxdesk.icns"
cp "$ROOT_DIR/LICENSE" "$APP_BUNDLE/Contents/Resources/LICENSE"
cp "$ROOT_DIR/THIRD_PARTY_LICENSES.txt" "$APP_BUNDLE/Contents/Resources/THIRD_PARTY_LICENSES.txt"
cp "$ROOT_DIR/target/release/fluxdesk-gpui" "$APP_BUNDLE/Contents/MacOS/fluxdesk-gpui"
cp "$ROOT_DIR/target/release/fluxdesk-cli" "$APP_BUNDLE/Contents/MacOS/fluxdesk-cli"

for bin in "$APP_BUNDLE/Contents/MacOS/fluxdesk-gpui" "$APP_BUNDLE/Contents/MacOS/fluxdesk-cli"; do
  non_sys="$(otool -L "$bin" | tail -n +2 | awk '{print $1}' | grep -E '^(/opt/homebrew/|/usr/local/)' || true)"
  if [[ -n "$non_sys" ]]; then
    echo "Error: $bin links against non-system libraries:" >&2
    echo "$non_sys" >&2
    exit 1
  fi
done

EASYTIER_VERSION="v2.6.4"
MACOS_ARCH="$(uname -m)"
if [[ "$MACOS_ARCH" == "arm64" ]]; then
  EASYTIER_ARCH="aarch64"
else
  EASYTIER_ARCH="x86_64"
fi

resolve_easytier_dir() {
  if [[ -n "${EASYTIER_DIR:-}" && -f "$EASYTIER_DIR/easytier-core" && -f "$EASYTIER_DIR/easytier-cli" ]]; then
    echo "$EASYTIER_DIR"
    return
  fi

  local base found
  for base in "$ROOT_DIR/sidecar/easytier" "$ROOT_DIR/runtime/easytier"; do
    if [[ -d "$base" ]]; then
      found="$(find "$base" -type f -name easytier-core | head -n 1 || true)"
      if [[ -n "$found" && -f "$(dirname "$found")/easytier-cli" ]]; then
        dirname "$found"
        return
      fi
    fi
  done

  local cache_dir="$ROOT_DIR/sidecar/easytier"
  local zip_path="$cache_dir/easytier-macos-${EASYTIER_ARCH}-${EASYTIER_VERSION}.zip"
  local url="https://github.com/EasyTier/EasyTier/releases/download/${EASYTIER_VERSION}/easytier-macos-${EASYTIER_ARCH}-${EASYTIER_VERSION}.zip"
  mkdir -p "$cache_dir"
  echo "Downloading EasyTier ${EASYTIER_VERSION} runtime from ${url}..." >&2
  curl -fsSL "$url" -o "$zip_path"
  unzip -qo "$zip_path" -d "$cache_dir"

  found="$(find "$cache_dir" -type f -name easytier-core | head -n 1 || true)"
  if [[ -z "$found" || ! -f "$(dirname "$found")/easytier-cli" ]]; then
    echo "Failed to locate easytier-core/easytier-cli after extracting $zip_path" >&2
    exit 1
  fi
  dirname "$found"
}

RESOLVED_EASYTIER_DIR="$(resolve_easytier_dir)"
echo "Bundling EasyTier runtime from $RESOLVED_EASYTIER_DIR..."
cp "$RESOLVED_EASYTIER_DIR/easytier-core" "$APP_BUNDLE/Contents/MacOS/runtime/easytier/"
cp "$RESOLVED_EASYTIER_DIR/easytier-cli" "$APP_BUNDLE/Contents/MacOS/runtime/easytier/"
chmod +x "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-core" \
  "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-cli"

if [[ -z "$SIGN_IDENTITY" && -z "$DEV_SIGN_IDENTITY" ]]; then
  DEV_SIGN_IDENTITY="$(security find-identity -v -p codesigning 2>/dev/null \
    | sed -n 's/.*"\(.*\)".*/\1/p' \
    | grep -E 'FluxDesk|Apple Development' \
    | head -n 1 || true)"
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
elif [[ -n "$DEV_SIGN_IDENTITY" ]]; then
  echo "Signing app bundle with local dev certificate ($DEV_SIGN_IDENTITY)..."
  if [[ -f "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-core" ]]; then
    codesign --force --sign "$DEV_SIGN_IDENTITY" \
      "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-core"
  fi
  if [[ -f "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-cli" ]]; then
    codesign --force --sign "$DEV_SIGN_IDENTITY" \
      "$APP_BUNDLE/Contents/MacOS/runtime/easytier/easytier-cli"
  fi
  codesign --force --entitlements "$ENTITLEMENTS" \
    --sign "$DEV_SIGN_IDENTITY" "$APP_BUNDLE/Contents/MacOS/fluxdesk-cli"
  codesign --force --entitlements "$ENTITLEMENTS" \
    --sign "$DEV_SIGN_IDENTITY" "$APP_BUNDLE"
  codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"
else
  echo "No signing certificate found; applying ad-hoc dev signature (TCC resets on rebuild)."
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

#!/usr/bin/env bash
# Modified in the RainWatcher2077 fork for countdowns, localization and local builds.
# scripts/build-app-bundle.sh
#
# Build OpenLid.app. Three profiles:
#
#   PROFILE=local ./scripts/build-app-bundle.sh
#                                           — LOCAL (ad-hoc signed, per-session
#                                              macOS approval, no LaunchDaemon).
#
#   ./scripts/build-app-bundle.sh           — DEV (default; ad-hoc signed,
#                                              permissive helper code-req,
#                                              for local development only).
#
#   PROFILE=release ./scripts/build-app-bundle.sh
#                                           — RELEASE (Developer ID signed,
#                                              strict Team-ID-pinned helper
#                                              code-req, ready for notarization).
#
# Output goes to `target/bundle/OpenLid.app`. The `target/` directory is
# Cargo-managed; Spotlight skips it; the .app is then installed to
# /Applications by scripts/dev-install-app.sh or by the user dragging it.
set -euo pipefail

cd "$(dirname "$0")/.."

PROFILE="${PROFILE:-dev}"
case "$PROFILE" in
    dev|local|release) ;;
    *)
        echo "Unknown PROFILE=$PROFILE. Use PROFILE=dev, PROFILE=local or PROFILE=release." >&2
        exit 1
        ;;
esac

if [ "$PROFILE" = "release" ]; then
    CARGO_PROFILE_FLAG="--release"
    CARGO_TARGET_DIR_SUFFIX="release"
    OPEN_LID_HELPER_PROFILE="prod"
    SIGNING_IDENTITY="${SIGNING_IDENTITY:-Developer ID Application: Diyan Bogdanov (X5SZL4562S)}"
    SIGN_OPTS=(--force --sign "$SIGNING_IDENTITY" --options runtime --timestamp)
else
    CARGO_PROFILE_FLAG=""
    CARGO_TARGET_DIR_SUFFIX="debug"
    OPEN_LID_HELPER_PROFILE="dev"
    if [ "$PROFILE" = "local" ]; then
        CARGO_PROFILE_FLAG="--release"
        CARGO_TARGET_DIR_SUFFIX="release"
        OPEN_LID_HELPER_PROFILE="none"
    fi
    SIGNING_IDENTITY="-"
    SIGN_OPTS=(--force --sign - --options runtime)
fi

echo "Building profile=${PROFILE}, helper code-req=${OPEN_LID_HELPER_PROFILE}, signing=${SIGNING_IDENTITY}"

if [ "$PROFILE" = "local" ]; then
    cargo build --locked --release -p openlid --features local-session
else
    OPEN_LID_HELPER_PROFILE="$OPEN_LID_HELPER_PROFILE" \
        cargo build $CARGO_PROFILE_FLAG -p openlid -p openlid-helper
fi

BUNDLE_DIR="target/bundle"
APP="${BUNDLE_DIR}/OpenLid.app"
mkdir -p "$BUNDLE_DIR"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
mkdir -p "$APP/Contents/Resources"

# Belt-and-suspenders: tell Spotlight to never index target/ even if a user
# tweaks their indexer settings.
touch target/.metadata_never_index 2>/dev/null || true

cp "target/${CARGO_TARGET_DIR_SUFFIX}/openlid" "$APP/Contents/MacOS/openlid"
cp resources/app/Info.plist "$APP/Contents/Info.plist"
cp LICENSE NOTICE "$APP/Contents/Resources/"
if [ "$PROFILE" != "local" ]; then
    mkdir -p "$APP/Contents/Library/LaunchDaemons"
    cp "target/${CARGO_TARGET_DIR_SUFFIX}/openlid-helper" "$APP/Contents/MacOS/openlid-helper"
    cp resources/helper/io.openlid.helper.plist "$APP/Contents/Library/LaunchDaemons/io.openlid.helper.plist"
else
    /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName OpenLid Local" "$APP/Contents/Info.plist"
fi

# App icon
if [ ! -f resources/app/AppIcon.icns ]; then
    echo "App icon missing — generating it…"
    ./scripts/generate-icon.sh
fi
cp resources/app/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"

# ─────────────────────────────────────────────────────────────────────────────
# Sign. Order matters: nested binaries first, then the bundle. Neither binary
# needs special entitlements beyond hardened runtime: no JIT, no DYLD loading
# of unsigned libraries, no sandbox-grant requests. If we ever need to attach
# entitlements (e.g., for Mac App Store distribution), the *.entitlements
# files at resources/{app,helper}/ are the place to add them.
# ─────────────────────────────────────────────────────────────────────────────
if [ "$PROFILE" != "local" ]; then
    codesign "${SIGN_OPTS[@]}" "$APP/Contents/MacOS/openlid-helper"
fi
codesign "${SIGN_OPTS[@]}" "$APP/Contents/MacOS/openlid"
codesign "${SIGN_OPTS[@]}" --deep "$APP"

# Verify signing actually worked
codesign --verify --deep --strict --verbose=2 "$APP" 2>&1 | tail -3

echo
echo "Built $APP (profile=$PROFILE, signed by: $SIGNING_IDENTITY)"
if [ "$PROFILE" = "dev" ]; then
    echo
    echo "Next steps for local dev:"
    echo "  ./scripts/dev-install-app.sh"
elif [ "$PROFILE" = "release" ]; then
    echo
    echo "Next steps for release:"
    echo "  • Notarize: xcrun notarytool submit --wait …"
    echo "  • Staple:   xcrun stapler staple $APP"
    echo "  • DMG:      create-dmg … (release.yml handles this in CI)"
fi

#!/usr/bin/env bash
# Modified in the RainWatcher2077 fork for countdowns, localization and local builds.
# scripts/build-app-bundle.sh
#
# Build OpenLid.app. Four profiles:
#
#   PROFILE=daemon ./scripts/build-app-bundle.sh
#                                           — DAEMON (ad-hoc signed fork with
#                                              a separately installed helper).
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
    dev|local|daemon|release) ;;
    *)
        echo "Unknown PROFILE=$PROFILE. Use dev, local, daemon or release." >&2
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
    if [ "$PROFILE" = "local" ] || [ "$PROFILE" = "daemon" ]; then
        CARGO_PROFILE_FLAG="--release"
        CARGO_TARGET_DIR_SUFFIX="release"
        if [ "$PROFILE" = "daemon" ]; then
            OPEN_LID_HELPER_PROFILE="daemon"
        else
            OPEN_LID_HELPER_PROFILE="none"
        fi
    fi
    SIGNING_IDENTITY="-"
    SIGN_OPTS=(--force --sign - --options runtime)
fi

echo "Building profile=${PROFILE}, helper code-req=${OPEN_LID_HELPER_PROFILE}, signing=${SIGNING_IDENTITY}"

if [ "$PROFILE" = "daemon" ]; then
    # Build the app only after signing the exact helper it will install.
    OPEN_LID_HELPER_PROFILE="$OPEN_LID_HELPER_PROFILE" \
        cargo build --release --locked -p openlid-helper --features local-daemon
elif [ "$PROFILE" = "local" ]; then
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

cp resources/app/Info.plist "$APP/Contents/Info.plist"
cp LICENSE NOTICE "$APP/Contents/Resources/"
if [ "$PROFILE" = "daemon" ]; then
    APP_ID="io.github.rainwatcher2077.openlid"
    HELPER="$APP/Contents/MacOS/openlid-helper"
    /usr/libexec/PlistBuddy -c "Set :CFBundleIdentifier $APP_ID" "$APP/Contents/Info.plist"
    /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName OpenLid 中文版" "$APP/Contents/Info.plist"
    cp "target/${CARGO_TARGET_DIR_SUFFIX}/openlid-helper" "$HELPER"
    codesign "${SIGN_OPTS[@]}" --identifier "$APP_ID.helper" "$HELPER"
    codesign --verify --strict "$HELPER"
    HELPER_SHA256="$(shasum -a 256 "$HELPER" | awk '{print $1}')"
    OPENLID_HELPER_SHA256="$HELPER_SHA256" \
        cargo build --release --locked -p openlid --features local-daemon
elif [ "$PROFILE" != "local" ]; then
    mkdir -p "$APP/Contents/Library/LaunchDaemons"
    cp "target/${CARGO_TARGET_DIR_SUFFIX}/openlid-helper" "$APP/Contents/MacOS/openlid-helper"
    cp resources/helper/io.openlid.helper.plist "$APP/Contents/Library/LaunchDaemons/io.openlid.helper.plist"
else
    /usr/libexec/PlistBuddy -c "Set :CFBundleDisplayName OpenLid Local" "$APP/Contents/Info.plist"
fi
cp "target/${CARGO_TARGET_DIR_SUFFIX}/openlid" "$APP/Contents/MacOS/openlid"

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
if [ "$PROFILE" = "daemon" ]; then
    # --deep signing would replace the helper signature after its digest
    # has been compiled into the app. Recursing during verification is safe.
    codesign "${SIGN_OPTS[@]}" "$APP"
    printf '%s  %s\n' "$HELPER_SHA256" "$HELPER" | shasum -a 256 -c -
else
    if [ "$PROFILE" != "local" ]; then
        codesign "${SIGN_OPTS[@]}" "$APP/Contents/MacOS/openlid-helper"
    fi
    codesign "${SIGN_OPTS[@]}" "$APP/Contents/MacOS/openlid"
    codesign "${SIGN_OPTS[@]}" --deep "$APP"
fi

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

#!/bin/sh
set -eu

project=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
cd "$project"
if [ "$(uname -s)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
    echo "Elite Studio.app must be built on Apple Silicon macOS." >&2
    exit 1
fi

plist="$project/packaging/Info.plist"
/usr/bin/plutil -lint "$plist" >/dev/null
MACOSX_DEPLOYMENT_TARGET=$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$plist")
export MACOSX_DEPLOYMENT_TARGET
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$project/target}"
sign_identity=${ELITE_STUDIO_SIGN_IDENTITY:-$(git config --local --get eliteStudio.signingIdentity 2>/dev/null || true)}
sign_identity=${sign_identity:--}
if [ "${ELITE_STUDIO_DISTRIBUTION:-0}" = 1 ]; then
    if [ "$sign_identity" = - ]; then
        echo "Distribution builds require a Developer ID Application signing identity." >&2
        exit 1
    fi
    set -- --timestamp --options runtime
else
    set -- --timestamp=none
fi
output_dir=${ELITE_STUDIO_OUTPUT_DIR:-"$project/dist"}
mkdir -p "$output_dir"
destination="$output_dir/Elite Studio.app"
stage=$(mktemp -d "$output_dir/.build.XXXXXXXX")
previous="$stage/previous.app"

cleanup() {
    status=$?
    trap - EXIT
    if [ -d "$previous" ] && [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
        if ! mv -- "$previous" "$destination"; then
            printf 'Previous app preserved at %s\n' "$previous" >&2
            exit 1
        fi
    fi
    rm -rf -- "$stage"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

app="$stage/Elite Studio.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Helpers" "$app/Contents/Resources"
install -m 644 "$plist" "$app/Contents/Info.plist"
install -m 644 "$project/packaging/EliteStudio.icns" "$app/Contents/Resources/"
/usr/bin/xcrun swift "$project/packaging/installer-background.swift" \
    "$app/Contents/Resources/installer-background.tiff"
install -m 644 "$project/LICENSE" "$app/Contents/Resources/LICENSE-Elite-Studio"
build_binary() {
    if [ "$ELITE_FIRMWARE" = 1 ]; then
        cargo build --locked --release -p "$1" --features experimental-firmware-install
    else
        cargo build --locked --release -p "$1"
    fi
}
ELITE_FIRMWARE=${ELITE_STUDIO_EXPERIMENTAL_FIRMWARE:-0}
if [ "$ELITE_FIRMWARE" = 1 ] && [ "${ELITE_STUDIO_DISTRIBUTION:-0}" = 1 ]; then
    echo "Experimental firmware installation is unavailable in distribution builds." >&2
    exit 1
fi
build_binary elite-studio-profile
install -m 755 "$CARGO_TARGET_DIR/release/elite-studio-profile" "$app/Contents/Helpers/elite-studio-profile"
install -m 644 "$project/helper/LICENSE-xbelite2-configurator" "$app/Contents/Resources/"
install -m 644 "$project/helper/LICENSE-xboxctl" "$app/Contents/Resources/"
install -m 644 "$project/helper/libusb/LICENSE" "$app/Contents/Resources/LICENSE-libusb"

helper="$app/Contents/Helpers/elite-studio-profile"
/usr/bin/codesign --force "$@" --sign "$sign_identity" "$helper"
if [ "${ELITE_STUDIO_DISTRIBUTION:-0}" = 1 ] &&
    ! /usr/bin/codesign -dv --verbose=2 "$helper" 2>&1 | grep -q '^Authority=Developer ID Application:'; then
    echo "Distribution builds require a Developer ID Application certificate." >&2
    exit 1
fi
helper_hash=$(/usr/bin/shasum -a 256 < "$helper")
ELITE_STUDIO_HELPER_SHA256=${helper_hash%% *} build_binary elite-studio
install -m 755 "$CARGO_TARGET_DIR/release/elite-studio" "$app/Contents/MacOS/elite-studio"
/usr/bin/codesign --force "$@" --sign "$sign_identity" "$app"
/usr/bin/codesign --verify --deep --strict "$app"

if [ -e "$destination" ] || [ -L "$destination" ]; then
    current_id=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$destination/Contents/Info.plist" 2>/dev/null || true)
    if [ -L "$destination" ] || [ "$current_id" != local.elite-studio ]; then
        echo "Cannot replace existing item at $destination." >&2
        exit 1
    fi
    mv -- "$destination" "$previous"
fi
mv -- "$app" "$destination"
printf '%s\n' "$destination"

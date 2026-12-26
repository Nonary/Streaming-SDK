#!/bin/bash
# Add the complete controller payload to a fresh host app before outer signing.
# Does not launch the receiver, install a system driver or change any grants.
set -euo pipefail
[[ $# == 2 ]] || { echo 'Usage: bash bundle.sh HOST.app CACHE_DIR' >&2; exit 2; }
src=$(cd "$(dirname "$0")" && pwd -P)
app=$(cd "$1" && pwd -P)
[[ "$app" == *.app && ! -L "$1" && -d "$app/Contents/MacOS" && -f "$app/Contents/Info.plist" ]] || {
    echo 'Expected a staged application with Contents/Info.plist and Contents/MacOS.' >&2
    exit 1
}
# Keep existing app content intact, including any earlier signed build.
for path in "$app"/Contents{,/MacOS,/Helpers,/Resources}; do
    [[ ! -L "$path" ]] || { echo "Refusing linked app directory: $path" >&2; exit 1; }
done
for path in "$app"/Contents/{_CodeSignature,Helpers/"USBIP Client.app",Helpers/dualsense-check,Resources/Controllers}; do
    [[ ! -e "$path" && ! -L "$path" ]] || { echo "Refusing to replace $path" >&2; exit 1; }
done
mkdir -p "$2"
cache=$(cd "$2" && pwd -P)
[[ "$cache/" != "$app/"* ]] || { echo 'Choose a cache outside the app.' >&2; exit 1; }
work=$(mktemp -d "$(dirname "$app")/.controllers.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT

# Assemble and verify privately, leaving the original receiver signature intact.
bash "$src/assets.sh" "$cache" "$work"
stage="$work/Host.app/Contents"
helpers="$stage/Helpers"
config="$stage/Resources/Controllers"
mkdir -p "$helpers" "$config"
/usr/bin/ditto -xk "$work/inputs/MacUSBIP-0.1.58.zip" "$helpers"
bash "$src/hal/build.sh" "$work/inputs"
mv "$work/inputs/StreamingHaptics.driver" "$work/notices" "$config/"
mv "$work/inputs/dualsense-check" "$helpers/"
cp "$src/hal/manage.sh" "$config/"
sign=(--force --sign "${SIGN_IDENTITY:--}")
if [[ "${SIGN_IDENTITY:--}" != - ]]; then
    sign+=(--options runtime --timestamp)
    /usr/bin/codesign "${sign[@]}" "$config/StreamingHaptics.driver"
fi
/usr/bin/codesign "${sign[@]}" --identifier org.streaming-sdk.dualsense.check "$helpers/dualsense-check"
bash "$src/verify.sh" "$work/Host.app"

mkdir -p "$app/Contents/Helpers" "$app/Contents/Resources"
mv "$helpers/USBIP Client.app" "$helpers/dualsense-check" "$app/Contents/Helpers/"
mv "$config" "$app/Contents/Resources/"

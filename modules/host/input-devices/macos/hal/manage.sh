#!/bin/bash
# Explicit, local-only administration. No changes at SDK or host startup.
set -euo pipefail
export PATH=/usr/bin:/usr/sbin:/bin:/sbin
base=/Library/Audio/Plug-Ins
name=StreamingHaptics.driver
dest="$base/HAL/$name"
source_dir=$(cd "${2:?usage: bash manage.sh check|install|remove BUILD_DIRECTORY}" && pwd -P)
bundle="$source_dir/$name"

check_bundle() {
    [[ -d "$1" && ! -L "$1" && -z "$(find "$1" -type l -print)" ]] || {
        echo "Expected a standalone StreamingHaptics.driver bundle." >&2
        exit 1
    }
    codesign --verify --strict '-R=identifier "org.streaming-sdk.dualsense.audio"' "$1"
}
check_bundle "$bundle"
hash=$(codesign -dv --verbose=4 "$bundle" 2>&1 | sed -n 's/^CDHash=//p')
[[ "$hash" =~ ^[0-9a-f]{40}$ ]]
requirement="identifier \"org.streaming-sdk.dualsense.audio\" and cdhash H\"$hash\""
echo "StreamingHaptics CDHash $hash"

case "$1" in
    check)
        if [[ -e "$dest" || -L "$dest" ]]; then
            check_bundle "$dest"
            codesign --verify --strict "-R=$requirement" "$dest"
            echo "This build is installed."
        else
            echo "No driver installed."
        fi
        exit 0 ;;
    install|remove) ;;
    *) echo "Expected check, install or remove" >&2; exit 2 ;;
esac

echo "This will $1 $dest and briefly restart CoreAudio."
if [[ "$1" == install ]]; then
    if [[ -e "$dest" || -L "$dest" ]]; then
        echo "Remove the existing build first." >&2
        exit 1
    fi
    # Stage outside the directory scanned by CoreAudio. Check the signature
    # again on the staged copy before making anything visible to the service.
    stage=$(sudo mktemp -d "$base/.StreamingHaptics.XXXXXXXX")
    trap 'sudo rm -rf -- "$stage"' EXIT
    sudo ditto "$bundle" "$stage/$name"
    sudo codesign --verify --strict "-R=$requirement" "$stage/$name"
    sudo chown -R root:wheel "$stage/$name"
    sudo chmod -R go-w,a+rX "$stage/$name"
    sudo mv -n "$stage/$name" "$dest"
    sudo rmdir "$stage"
    trap - EXIT
else
    check_bundle "$dest"
    codesign --verify --strict "-R=$requirement" "$dest"
    sudo rm -rf -- "$dest"
fi
sudo killall -TERM coreaudiod

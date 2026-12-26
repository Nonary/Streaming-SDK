#!/bin/bash
# Check the nested controller payload before signing or distributing a host.
set -euo pipefail
[[ $# == 1 ]] || { echo 'Usage: bash verify.sh HOST.app' >&2; exit 2; }
app=$(cd "$1" && pwd -P)
helpers="$app/Contents/Helpers"
receiver="$helpers/USBIP Client.app"
config="$app/Contents/Resources/Controllers"
driver="$config/StreamingHaptics.driver"
# Keep this requirement aligned with streaming_usbip::macos::MacUsbIp.
requirement='anchor apple generic and identifier "com.tarekwqasfy.usbip" and certificate leaf[subject.OU] = "9NND3237CS" and entitlement["com.apple.developer.usb.host-controller-interface"] exists'

for item in "$app/Contents" "$helpers" "$receiver" "$helpers/dualsense-check" \
        "$app/Contents/Resources" "$config" "$driver" "$config/manage.sh" "$config/notices"; do
    [[ -e "$item" && ! -L "$item" ]] || { echo "Missing or linked controller file: $item" >&2; exit 1; }
done
[[ $(/usr/bin/plutil -extract CFBundleShortVersionString raw "$receiver/Contents/Info.plist") == 0.1.58 ]]
/usr/bin/codesign --verify --deep --strict "$receiver"
/usr/bin/codesign --verify --strict "-R=$requirement" "$receiver/Contents/MacOS/USBIPMac"
/usr/bin/codesign --verify --strict '-R=identifier "org.streaming-sdk.dualsense.audio"' "$driver"
/usr/bin/codesign --verify --strict '-R=identifier "org.streaming-sdk.dualsense.check"' "$helpers/dualsense-check"
[[ -x "$helpers/dualsense-check" && -s "$config/manage.sh" ]]
cd "$config/notices"
for item in SOURCES.md LICENSE.inputtino LICENSE.libvirtualgamepad \
        MacUSBIP-0.1.58/{LICENSE,THIRD-PARTY-NOTICES.md,Server/usbipd-peer/LICENSE} \
        MacUSBIP-0.1.58/licenses/{Go-LICENSE,Go-PATENTS,jiegec-usbip-MIT,libASPL-MIT,usbip-win2-BSD-2-Clause}.txt \
        MacUSBIP-0.1.58/ThirdParty/libASPL/{LICENSE,LICENSE.apple2012,LICENSE.apple2020} \
        libASPL-3.1.2/{LICENSE,LICENSE.apple2012,LICENSE.apple2020}; do
    [[ -s "$item" && ! -L "$item" ]] || { echo "Missing controller notice: $item" >&2; exit 1; }
done
for license in LICENSE LICENSE.apple2012 LICENSE.apple2020; do
    cmp "libASPL-3.1.2/$license" "$driver/Contents/Resources/$license"
done
echo 'Verified MacUSBIP 0.1.58, StreamingHaptics, channel diagnostic and controller notices.'

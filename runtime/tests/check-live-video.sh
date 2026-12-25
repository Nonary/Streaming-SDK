#!/usr/bin/env bash
# Opt-in GameStream integration across two disposable virtual X11 displays.
set -euo pipefail

sdk=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
usage() {
    echo "Usage: $0 [--client EXECUTABLE STORAGE_ID DISPLAY_NAME] [--audio | --resume-status | --vaapi-recovery | --embedded]" >&2
    exit 2
}

# An external client can use its regular SDK command set. The example also
# exposes 'watch' to exercise its own embedded API path.
target=$(realpath -m -- "${CARGO_TARGET_DIR:-$sdk/examples/client/target}")
if [[ ${1:-} == --client ]]; then
    [[ $# -ge 4 && -f $2 && -x $2 && -n $3 && -n $4 ]] || usage
    example=no
    backend=$(realpath -- "$2")
    storage_id=$3
    display_name=$4
    shift 4
    [[ ${1:-} != --embedded ]] || usage
else
    example=yes
    backend="$target/debug/standalone-client"
    storage_id=standalone-client
    display_name="Standalone Player"
fi
[[ $# -le 1 ]] || usage
case ${1:-} in
    ""|--audio|--resume-status|--vaapi-recovery|--embedded) ;;
    *) usage ;;
esac
cd "$sdk"

dependencies=(bwrap timeout ip Xvnc xdpyinfo xauth python3 vibeshine)
if [[ $# == 1 && "$1" == --audio ]]; then
    dependencies+=(dbus-daemon pipewire pipewire-pulse wireplumber pactl parec ffmpeg)
fi
for dependency in "${dependencies[@]}"; do
    if [[ ! -x "/usr/bin/$dependency" ]]; then
        printf 'Missing integration test dependency: /usr/bin/%s\n' "$dependency" >&2
        exit 2
    fi
done
if ! /usr/bin/python3 -I -c 'from Xlib import X' >/dev/null 2>&1; then
    echo 'Missing integration test dependency: Python 3 Xlib' >&2
    exit 2
fi

if [[ "$example" == yes ]]; then
    CARGO_TARGET_DIR="$target" cargo build --manifest-path examples/client/Cargo.toml --locked --offline
fi

extra_mounts=()
if [[ $# == 1 && "$1" == --vaapi-recovery ]]; then
    render_node=/dev/dri/by-path/pci-0000:00:02.0-render
    if [[ ! -c "$render_node" ]]; then
        echo "Missing Intel render node: $render_node" >&2
        exit 2
    fi
    test_bin=$(CARGO_TARGET_DIR="$target" cargo test --manifest-path runtime/Cargo.toml --lib --locked --offline \
        --no-run --message-format=json | /usr/bin/python3 -I -c '
import json
import sys
for line in sys.stdin:
    item = json.loads(line)
    if item.get("reason") == "compiler-artifact" and item.get("executable"):
        print(item["executable"])
')
    [[ -x "$test_bin" ]]
    node=$(realpath -- "$render_node")
    render_name=${node##*/}
    pci_device=$(realpath -- "/sys/class/drm/$render_name/device")
    device_number=$(<"/sys/class/drm/$render_name/dev")
    if [[ "$node" != /dev/dri/renderD* || "$pci_device" != /sys/devices/pci*/0000:00:02.0 ]]; then
        echo "Unexpected Intel render-node or PCI metadata path" >&2
        exit 2
    fi
    extra_mounts=(--dev-bind "$node" "$node"
                  --ro-bind "$pci_device" "$pci_device"
                  --symlink "$pci_device/drm/$render_name" "/sys/class/drm/$render_name"
                  --symlink "$pci_device/drm/$render_name" "/sys/dev/char/$device_number"
                  --setenv MOONLIGHT_TEST_RENDER_NODE "$node"
                  --setenv LIBVA_DRIVER_NAME iHD
                  --ro-bind "$test_bin" /test/vaapi-tests)
fi

# Only the installed toolchain, three read-only system data paths, the test
# driver and the client are visible. /work, /tmp, /run are private. The real home directory is absent.
exec /usr/bin/timeout --kill-after=5s 90s /usr/bin/bwrap \
    --die-with-parent --new-session --unshare-net --unshare-pid --unshare-ipc \
    --clearenv --setenv PATH /usr/bin --setenv LANG C.UTF-8 \
    --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/lib /lib \
    --symlink usr/lib /lib64 --dev /dev --proc /proc --tmpfs /tmp \
    --tmpfs /work --dir /run --dir /etc \
    --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group \
    --ro-bind /etc/fonts /etc/fonts \
    --setenv STREAMING_TEST_CLIENT_ID "$storage_id" --setenv STREAMING_TEST_CLIENT_NAME "$display_name" \
    --ro-bind "$backend" /test/client \
    --ro-bind "$sdk/runtime/tests/check-live-video.py" /test/check-live-video.py \
    "${extra_mounts[@]}" --chdir /work -- /usr/bin/python3 -I -u /test/check-live-video.py "$@"

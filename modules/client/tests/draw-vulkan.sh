#!/bin/sh
# No window or display server needed. VK_DRIVER_FILES can select Lavapipe.
set -eu
sdk=$(cd "$(dirname "$0")/../../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
(
    cd "$work"
    qmake6 "$sdk/modules/client/pyro/linux.pro"
    make -j"${JOBS:-4}" test_present
    ./test_present metadata
    ./test_present planar
    ./test_present plugins
)
M7_PYRO_LIB_DIR="$work" cargo test --manifest-path "$sdk/runtime/Cargo.toml" \
    --locked vulkan_draw_loads_sdk_examples -- --ignored --nocapture

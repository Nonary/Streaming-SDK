"""Exercise the public planar ABI in a disposable SDL client package."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

NATIVE = "macos" if sys.platform == "darwin" else "linux"
if sys.platform == "android" or hasattr(sys, "getandroidapilevel"):
    NATIVE = "android"


def test(executable, root, vulkan, target=NATIVE, runner=None):
    sdk = Path(__file__).resolve().parents[2]
    plugins = root / "core-plugins"
    plugins.mkdir()
    (root / "portable.dat").touch()
    player = ([runner.resolve()] if runner else []) + [shutil.copy2(executable.resolve(), root)]
    fixture = root / "units"
    fixture.write_bytes(b"".join(bytes([0, 0, 0, 5, 0, 0, 1, 0x65, level]) for level in range(16, 21)))
    library = "core.video-decode.planar"
    default_cc = os.environ.get("CC_aarch64_linux_android", "cc") if target == "android" else "cc"
    cc = os.environ.get("CC", default_cc)
    flag, suffix = ("-dynamiclib", "dylib") if target == "macos" else ("-shared", "so")
    subprocess.run([cc, "-std=c11", flag, "-fPIC", "-Wall", "-Wextra", "-Werror",
                    "-I", sdk / "client/include", sdk / "runtime/native/tests/planar_provider.c",
                    "-o", plugins / f"{library}.{suffix}"], check=True)
    for slot in ("video-decode", "video-filter", "video-render"):
        binding = dict(id=f"core.{slot}.planar", contract=slot + ("/2" if slot == "video-render" else "/1"), name="Test " + slot)
        if slot != "video-decode":
            binding["library"] = library
        (plugins / (slot + ".json")).write_text(json.dumps(binding))
    env = dict(os.environ, M7_CORE_SANDBOX="off", HOME=str(root), XDG_DATA_HOME=str(root / "data"),
               SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy")
    profiles = {
        "h264": 1, "h264-444": 4,
        "hevc": 0x100, "hevc10": 0x200, "hevc-444": 0x400, "hevc10-444": 0x800,
        "av1": 0x1000, "av110": 0x2000, "av1-444": 0x4000, "av110-444": 0x8000,
        "pyrowave": 0x10000, "pyrowave-444": 0x20000,
        "pyrowave10": 0x40000, "pyrowave10-444": 0x80000,
    }
    profiles.update({p + "-hdr": f for p, f in profiles.items() if "10" in p})
    for profile, code in profiles.items():
        env.update(M7_EXPECT_FORMAT=hex(code), M7_EXPECT_HDR="1" if profile.endswith("-hdr") else "0")
        result = subprocess.run([*player, "video-fixture", fixture, "--mode=256x256x60",
                                 "--profile=" + profile], env=env, cwd=root,
                                capture_output=True, text=True, timeout=15)
        assert result.returncode == 0, result
        assert "access units 5, decoded 5, submitted 5" in result.stdout, result
        decoded, filtered = re.findall(r"SHA-256: ([0-9a-f]{64})", result.stdout)
        assert decoded != filtered, result
        print(profile, "decoder, filter and renderer passed")

    # An explicitly selected software provider must not be silently bypassed
    # by device discovery, even on a host with working VA-API hardware.
    env.update(M7_EXPECT_FORMAT=hex(profiles["hevc10"]), M7_EXPECT_HDR="0")
    choices = ["--decoder=hardware"]
    if target == "linux":
        choices.extend(["--vaapi", f"--vaapi={root / 'absent-device'}"])
    for choice in choices:
        result = subprocess.run([*player, "video-fixture", fixture, "--mode=256x256x60",
                                 "--profile=hevc10", choice], env=env, cwd=root,
                                capture_output=True, text=True, timeout=15)
        assert result.returncode != 0 and "does not satisfy the requested decoder policy" in result.stderr, result
    print("packaged decoder policy checks passed")

    # video-render/2 has no timing or layout callbacks. Reject these before
    # opening any media provider or creating a misleading empty feed.
    timing = root / "timing"
    layout = root / "layout.json"
    layout.write_text(json.dumps(dict(contract="stats-layout/1", scale_percent=100, rows=["cpu_prepare"])))
    for flag in (f"--timing-feed={timing}", f"--stats-layout={layout}"):
        result = subprocess.run([*player, "demo-video", flag], env=env, cwd=root,
                                capture_output=True, text=True, timeout=15)
        assert result.returncode != 0 and "require a built-in renderer" in result.stderr, result
        assert not timing.exists()
    (plugins / "video-render.json").unlink()
    for profile in ("hevc10", "h264-444"):
        env.update(M7_EXPECT_FORMAT=hex(profiles[profile]), M7_EXPECT_HDR="0")
        result = subprocess.run([*player, "video-fixture", fixture, "--mode=256x256x60",
                                 "--profile=" + profile], env=env, cwd=root,
                                capture_output=True, text=True, timeout=15)
        assert result.returncode != 0 and any(msg in result.stderr for msg in (
            "built-in SDL renderer supports 8-bit YUV 4:2:0",
            "Vulkan playback requires a native desktop window")), result
    print("renderer diagnostics and SDL format checks passed")
    if vulkan:
        # Keep the synthetic decoder and CPU filter. Only the renderer changes.
        env.update(SDL_VIDEODRIVER="x11", STREAMING_TEST_VULKAN_CPU="1")
        for profile, code in profiles.items():
            if code in (1, 0x100, 0x1000, 0x10000):
                continue
            env.update(M7_EXPECT_FORMAT=hex(code), M7_EXPECT_HDR="1" if profile.endswith("-hdr") else "0")
            result = subprocess.run([*player, "video-fixture", fixture, "--mode=256x256x60",
                                     "--profile=" + profile], env=env, cwd=root,
                                    capture_output=True, text=True, timeout=25)
            assert result.returncode == 0 and "Vulkan renderer" in result.stdout, result
            assert "access units 5, decoded 5, submitted 5" in result.stdout, result
            decoded, filtered = re.findall(r"SHA-256: ([0-9a-f]{64})", result.stdout)
            assert decoded != filtered, result
            print(profile, "decoder, filter and Vulkan upload passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("player", type=Path)
    parser.add_argument("--vulkan", action="store_true", help="also test the built-in Vulkan presenter under X11")
    parser.add_argument("--target", choices=("linux", "macos", "android"), default=NATIVE)
    parser.add_argument("--runner", type=Path, help="optional cross-target executable wrapper")
    args = parser.parse_args()
    if args.vulkan and args.target != "linux":
        parser.error("--vulkan requires a Linux player")
    with tempfile.TemporaryDirectory(prefix="planar-provider-") as work:
        test(args.player, Path(work), args.vulkan, args.target, args.runner)

"""Check the SDK-only client's SDL HUD, feed and failure paths offscreen."""
import argparse
import csv
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

NATIVE = "macos" if sys.platform == "darwin" else "linux"
if sys.platform == "android" or hasattr(sys, "getandroidapilevel"):
    NATIVE = "android"


def test(binary: Path, directory: Path, target=NATIVE, runner=None):
    exe = ([runner.resolve()] if runner else []) + [shutil.copy2(binary.resolve(), directory)]
    env = dict(os.environ, HOME=str(directory), XDG_DATA_HOME=str(directory / "data"),
               SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy")

    def run(*args, ok=True):
        result = subprocess.run([*exe, "demo-video", *args], env=env, cwd=directory,
                                capture_output=True, text=True, timeout=40)
        assert result.returncode == 0 if ok else result.returncode > 0, result
        assert "[stats] overlay disabled" not in result.stderr, result
        return result.stdout

    clip = Path(__file__).resolve().parent / "assets/sweep-720p.h264au"
    result = subprocess.run([*exe, "video-fixture", clip, "--wayland-feedback"], env=env,
                            cwd=directory, capture_output=True, text=True, timeout=40)
    if target == "linux":
        assert result.returncode == 0 and "submitted 60" in result.stdout, result
        assert result.stderr.count("[wayland] presentation feedback unavailable") == 1, result
        assert "[wayland] requested frame=" not in result.stdout, result
    else:
        assert result.returncode > 0 and "Wayland feedback requires Linux" in result.stderr, result

    layout = directory / "layout.json"
    layout.write_text(json.dumps({
        "contract": "stats-layout/1",
        "scale_percent": 116,
        "rows": ["cpu_submit_interval", "cpu_prepare", "frametime_graph", "stream_stats", "capture_latency"],
    }))
    for name, options in [("visible", [f"--stats-layout={layout}"]), ("hidden", [])]:
        path = directory / f"{name}.jsonl"
        trace = directory / f"trace-{name}"
        output = run(*options, f"--timing-feed={path}", f"--trace-dir={trace}")
        [frames] = trace.glob("session-*/frames.csv")
        with frames.open(newline="") as csvfile:
            rows = list(csv.DictReader(csvfile))
        count = len(rows)
        assert count > 2
        assert f"video totals: access units {count}, decoded {count}, submitted {count}" in output
        for i, row in enumerate(rows, start=1):
            assert int(row["frame"]) == int(row["present_id"]) == i
            assert int(row["sequence"]) == i - 1 and int(row["result"]) == 0
            assert int(row["decode_submit_us"]) <= int(row["decoded_us"])
            assert 0 < int(row["decoded_us"]) <= int(row["prepared_us"]) <= int(row["submitted_us"])
            assert int(row["display_us"]) == int(row["observed_us"]) == 0
        original = path.read_bytes()
        snapshots = [json.loads(line) for line in original.splitlines()]
        assert 2 <= len(snapshots) <= 41
        for row in snapshots:
            assert row["contract"] == "presentation-timing/1"
            assert row["presenter"] == "sdl-software"
            assert row["stream_fps"] == 60
            assert row["independent_flip_interval"] is None and row["flip_minus_target"] is None
            assert row["flip_age_us"] is None and row["capture_latency"] is None
            assert len(row["graph_frames"]) <= 64
            assert all(not f["display_interval_us"] for f in row["graph_frames"])
        assert any(s["stream_stats"] and s["stream_stats"]["rendered"] for s in snapshots)
        assert any(s["cpu_submit_interval"] and s["cpu_prepare"] and s["graph_frames"] for s in snapshots)
        run(f"--timing-feed={path}", ok=False)
        assert path.read_bytes() == original
        print(name, len(snapshots), "valid timing snapshots,", len(rows), "frame reports")
    layout.write_text('{"contract":"stats-layout/1","scale_percent":100,"rows":["bad_row"]}')
    run(f"--stats-layout={layout}", ok=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("player", type=Path)
    parser.add_argument("--target", choices=("linux", "macos", "android"), default=NATIVE)
    parser.add_argument("--runner", type=Path, help="optional cross-target executable wrapper")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="sdk-timing-") as scratch:
        test(args.player, Path(scratch), args.target, args.runner)

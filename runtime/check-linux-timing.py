"""Check the SDK-only client's Linux HUD, feed and failure paths offscreen."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


def test(binary: Path, directory: Path):
    exe = shutil.copy2(binary.resolve(), directory)
    env = dict(os.environ, HOME=str(directory), XDG_DATA_HOME=str(directory / "data"),
               SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy")

    def run(*args, ok=True):
        result = subprocess.run([exe, "demo-video", *args], env=env, cwd=directory,
                                capture_output=True, text=True, timeout=40)
        assert result.returncode == 0 if ok else result.returncode > 0, result
        assert "[stats] overlay disabled" not in result.stderr, result

    layout = directory / "layout.json"
    layout.write_text(json.dumps({
        "contract": "stats-layout/1",
        "scale_percent": 116,
        "rows": ["cpu_submit_interval", "cpu_prepare", "frametime_graph", "stream_stats", "capture_latency"],
    }))
    for name, options in [("visible", [f"--stats-layout={layout}"]), ("hidden", [])]:
        path = directory / f"{name}.jsonl"
        run(*options, f"--timing-feed={path}")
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
        print(name, len(snapshots), "valid timing snapshots")
    layout.write_text('{"contract":"stats-layout/1","scale_percent":100,"rows":["bad_row"]}')
    run(f"--stats-layout={layout}", ok=False)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="sdk-timing-") as scratch:
        test(Path(sys.argv[1]), Path(scratch))

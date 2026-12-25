"""Check independent host and viewer hooks on opposite ends of a real H.264 stream."""
import argparse
from contextlib import ExitStack
from itertools import zip_longest
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
sys.path[:0] = [str(ROOT / "examples" / name) for name in ("host-plugins", "plugin-only")]
import check as client
import verify_h264 as server


def verify(args, work, cleanup):
    # Build the existing C viewer and its unmodified Levels plugin. The host
    # and client have separate packages, processes and settings directories.
    viewer = client.Example(args, work, cleanup)
    levels = work / "levels"
    levels.mkdir(mode=0o700)
    subprocess.run([*viewer.cc, *client.SHARED, viewer.examples / "levels.c",
                    "-o", levels / (client.LEVELS + client.EXT)], check=True)
    shutil.copyfile(viewer.examples / "video-filter.json", levels / "video-filter.json")
    viewer.seal(levels)

    linked = client.linked_viewer(viewer)
    package = client.wrapper(linked, "choices", levels=levels)
    streams = server.verified_streams(args.host, work / "host.db")
    # Start with the unchanged viewer. Then run the owner's filter on its
    # own, decorate it, select a replacement and finally restore it.
    modes = ["plain", "levels", "owner", "decorated", "replacement", "decorated"]
    for mode, stream in zip_longest(modes, streams):
        client.check(mode is not None and stream is not None, "unexpected host stream count")
        source, gain, rgb = stream
        # The example decoder produces RGB. The example viewer expects 720p I420.
        frames = subprocess.check_output(
            [*client.FFMPEG, "-f", "rawvideo", "-video_size", "160x90", "-pix_fmt", "rgb24",
             "-i", "pipe:0", "-vf", "scale=1280:720:flags=neighbor", "-pix_fmt", "yuv420p",
             "-f", "rawvideo", "pipe:1"], input=rgb, timeout=30
        )
        if mode in ("plain", "levels"):
            run = viewer.run(viewer.empty if mode == "plain" else levels, pixels=frames)
        elif mode == "owner":
            run = linked.run(linked.empty, pixels=frames)
        else:
            selected = client.OWNER if mode == "decorated" else client.LEVELS
            linked.manage(package, "choose", "video-filter", selected)
            run = linked.run(package, pixels=frames)
        client.check((b"viewer open" in run.stderr) == (mode in ("owner", "decorated")),
                     "incorrect viewer implementation")
        client.check((b"decorator open" in run.stderr) == (mode == "decorated"),
                     "unexpected decorator selection")
        lift = {"plain": 0, "levels": 13, "owner": 3, "decorated": 3, "replacement": 13}[mode]
        actual = run.stdout
        if len(actual) != len(frames) or len(frames) != client.FRAME * 24:
            raise RuntimeError("viewer frame count changed")
        for offset in range(0, len(frames), client.FRAME):
            frame = frames[offset:offset + client.FRAME]
            expected = client.adjust(frame, lift) if lift else frame
            if mode == "decorated":
                expected = bytes([expected[0] ^ 128]) + expected[1:]
            if actual[offset:offset + client.FRAME] != expected:
                raise RuntimeError(f"unexpected output for {source} / {mode}, frame {offset // client.FRAME}")
        print(f"verified 24 H.264 frames, host {source} gain {gain}, viewer {mode} lift {lift}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", type=Path, required=True, help="standalone-plugin-host executable")
    parser.add_argument("--library", type=Path, required=True, help="streaming_plugins C library")
    parser.add_argument("--android-runner", help="runner for an Android ARM64 viewer")
    parser.set_defaults(sdk=ROOT)
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        verify(parser.parse_args(), Path(directory).resolve(), stack)

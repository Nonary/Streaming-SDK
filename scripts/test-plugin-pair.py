"""Check independent host and viewer hooks on opposite ends of a real H.264 stream."""
import argparse
from contextlib import ExitStack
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

    for index, (gain, rgb) in enumerate(server.verified_streams(args.host, work / "host.db")):
        # The example decoder produces RGB. The example viewer expects 720p I420.
        frames = subprocess.check_output(
            [*client.FFMPEG, "-f", "rawvideo", "-video_size", "160x90", "-pix_fmt", "rgb24",
             "-i", "pipe:0", "-vf", "scale=1280:720:flags=neighbor", "-pix_fmt", "yuv420p",
             "-f", "rawvideo", "pipe:1"], input=rgb, timeout=30
        )
        enabled = index >= 2
        actual = viewer.run(levels if enabled else viewer.empty, pixels=frames).stdout
        if len(actual) != len(frames) or len(frames) != client.FRAME * 24:
            raise RuntimeError("viewer frame count changed")
        for offset in range(0, len(frames), client.FRAME):
            frame = frames[offset:offset + client.FRAME]
            expected = client.adjust(frame, 13) if enabled else frame
            if actual[offset:offset + client.FRAME] != expected:
                raise RuntimeError(f"unexpected output on stream {index}, frame {offset // client.FRAME}")
        print(f"verified 24 H.264 frames, host gain {gain}, viewer luma lift {13 if enabled else 0}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", type=Path, required=True, help="standalone-plugin-host executable")
    parser.add_argument("--library", type=Path, required=True, help="streaming_plugins C library")
    parser.set_defaults(sdk=ROOT, android_runner=None)
    with tempfile.TemporaryDirectory() as directory, ExitStack() as stack:
        verify(parser.parse_args(), Path(directory).resolve(), stack)

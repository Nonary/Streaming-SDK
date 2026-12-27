#!/usr/bin/env python3
"""Make, pack and verify the six procedural benchmark clips. Video only, no audio.

Each clip is a 5 s HEVC Annex B stream packed as u32 big-endian length + access unit.
Writes clips/*.h265au and clips/manifest.json. Exits nonzero if any check fails.
"""
import hashlib
import json
import os
import struct
import subprocess
import sys
from pathlib import Path

B = Path(os.environ.get("BENCH_WORK", Path(__file__).resolve().parent.parent / "work")).resolve()
OUT = B / "clips"
FFMPEG = os.environ.get("FFMPEG", "ffmpeg")
FFPROBE = os.environ.get("FFPROBE", "ffprobe")
SECONDS = 5
MAX_UNIT = 1024 * 1024
# name, width, height, fps, Mbps, bit depth
CLIPS = [
    ("1440p60-8", 2560, 1440, 60, 40, 8),
    ("1440p120-8", 2560, 1440, 120, 70, 8),
    ("4k60-8", 3840, 2160, 60, 80, 8),
    ("4k120-8", 3840, 2160, 120, 150, 8),
    ("1440p120-10", 2560, 1440, 120, 70, 10),
    ("4k120-10", 3840, 2160, 120, 150, 10),
]


def run(args, **kw):
    return subprocess.run([str(a) for a in args], check=True, capture_output=True, **kw)


def encode(name, w, h, fps, mbps, depth, raw):
    kbps = mbps * 1000
    bufsize = min(6000, kbps // 10)  # kbit; keeps every access unit well under 1 MiB
    graph = (
        f"testsrc2=size={w}x{h}:rate={fps}:duration={SECONDS}[a];"
        f"mandelbrot=size={w // 4}x{h // 4}:rate={fps}:maxiter=300,"
        f"trim=duration={SECONDS},scale={w // 2}:{h // 2}[b];"
        "[a][b]overlay=x=W/2:y=H/2:shortest=1,"
        "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,"
        "noise=alls=12:allf=t+u:all_seed=20260701"
    )
    if depth == 10:
        # Temporal averaging after widening fills the two low bits with real values.
        graph += ",format=yuv420p10le,tmix=frames=2"
    graph += ",setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv[v]"
    params = ":".join([
        "bframes=0", "open-gop=0", f"keyint={fps}", f"min-keyint={fps}", "scenecut=0",
        "repeat-headers=1", "aud=1", "rc-lookahead=0", "frame-threads=1",
        f"vbv-maxrate={kbps}", f"vbv-bufsize={bufsize}",
        "colorprim=bt709", "transfer=bt709", "colormatrix=bt709", "range=limited",
        "log-level=error", "info=0",
    ])
    run([FFMPEG, "-hide_banner", "-loglevel", "error", "-y", "-filter_complex", graph,
         "-map", "[v]", "-an", "-frames:v", fps * SECONDS,
         "-c:v", "libx265", "-preset", "ultrafast", "-tune", "zerolatency",
         "-profile:v", "main10" if depth == 10 else "main",
         "-pix_fmt", "yuv420p10le" if depth == 10 else "yuv420p",
         "-b:v", f"{kbps}k", "-x265-params", params, "-f", "hevc", raw])


def split_on_aud(data):
    """Cut before every access unit delimiter (NAL type 35)."""
    starts, i = [], 0
    while (i := data.find(b"\x00\x00\x01", i)) >= 0:
        if (data[i + 3] >> 1) & 0x3F == 35:
            starts.append(i - 1 if i and data[i - 1] == 0 else i)
        i += 3
    assert starts and starts[0] == 0, "stream does not begin with an access unit delimiter"
    return [data[a:b] for a, b in zip(starts, starts[1:] + [len(data)])]


def unpack(path):
    data, units, i = path.read_bytes(), [], 0
    while i < len(data):
        (n,) = struct.unpack_from(">I", data, i)
        units.append(data[i + 4:i + 4 + n])
        assert len(units[-1]) == n
        i += 4 + n
    return units


def make(spec):
    name, w, h, fps, mbps, depth = spec
    raw, packed = OUT / f"{name}.hevc", OUT / f"{name}.h265au"
    encode(*spec, raw)
    data = raw.read_bytes()
    units = split_on_aud(data)
    packed.write_bytes(b"".join(struct.pack(">I", len(u)) + u for u in units))

    probe = json.loads(run([FFPROBE, "-v", "error", "-count_frames", "-show_streams",
                            "-show_entries", "frame=pict_type,key_frame", "-of", "json", raw]).stdout)
    stream = probe["streams"][0]
    packets = json.loads(run([FFPROBE, "-v", "error", "-show_entries", "packet=size",
                              "-of", "json", raw]).stdout)["packets"]
    kinds = [f["pict_type"] for f in probe["frames"]]
    keys = [i for i, f in enumerate(probe["frames"]) if f["key_frame"]]
    frames = fps * SECONDS
    actual = len(data) * 8 / SECONDS / 1e6
    checks = {
        "codec is HEVC": stream["codec_name"] == "hevc",
        "profile": stream["profile"] == ("Main 10" if depth == 10 else "Main"),
        "size": (stream["width"], stream["height"]) == (w, h),
        "pixel format": stream["pix_fmt"] == ("yuv420p10le" if depth == 10 else "yuv420p"),
        "bt709 limited": [stream.get(k) for k in ("color_primaries", "color_transfer",
                          "color_space", "color_range")] == ["bt709", "bt709", "bt709", "tv"],
        "no B-frames": stream["has_b_frames"] == 0 and "B" not in kinds,
        "closed 1 s GOP": keys == list(range(0, frames, fps)),
        "frame count": int(stream["nb_read_frames"]) == frames == len(kinds) == len(units),
        "split matches ffprobe packets": [len(u) for u in units] == [int(p["size"]) for p in packets],
        "bitrate within 10% of target": abs(actual / mbps - 1) <= 0.10,
        "largest unit <= 1 MiB": max(map(len, units)) <= MAX_UNIT,
        "payload identical after packing": b"".join(unpack(packed)) == data,
    }
    info = {
        "name": name, "file": str(packed), "width": w, "height": h, "fps": fps, "depth": depth,
        "profile": stream["profile"], "level": stream["level"], "encoder": "libx265",
        "colour": {k: stream.get(k) for k in ("color_primaries", "color_transfer",
                                              "color_space", "color_range")},
        "frames": len(units), "target_mbps": mbps, "actual_mbps": round(actual, 3),
        "largest_unit": max(map(len, units)), "bytes": packed.stat().st_size,
        "sha256": hashlib.sha256(packed.read_bytes()).hexdigest(),
        "payload_sha256": hashlib.sha256(data).hexdigest(),
        "checks": checks,
    }
    raw.unlink()  # the packed file holds the identical payload
    return info


def main():
    os.environ["SDL_AUDIODRIVER"] = "dummy"
    OUT.mkdir(exist_ok=True)
    manifest = {"ffmpeg": run([FFMPEG, "-version"]).stdout.decode().splitlines()[0], "clips": []}
    failed = False
    for spec in CLIPS:
        info = make(spec)
        manifest["clips"].append(info)
        bad = [k for k, ok in info["checks"].items() if not ok]
        failed |= bool(bad)
        print(f"{info['name']}: {info['actual_mbps']} Mbps, largest {info['largest_unit']}, "
              f"{'PASS' if not bad else 'FAIL ' + ', '.join(bad)}", flush=True)
        (OUT / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())

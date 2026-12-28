"""Replay the C reference plans with one language's real tests/peers consumer."""
import io
import json
import os
from pathlib import Path
import struct
import subprocess
import sys


def prepare():
    config = {
        "id": "org.example.repair",
        "version": "1.0.0",
        "private_data": str(Path("repair/data").absolute()),
        "bundled_plugins": str(Path("repair/plugins").absolute()),
    }
    Path("config").write_text(json.dumps(config))
    Path("reply0").write_bytes(b"true")
    expected = [("native.authorize", {
        "contract": "video-repair/2",
        "id": config["id"],
        "version": config["version"],
        "bundled_plugins": config["bundled_plugins"],
    })]
    methods = []

    def call(name, payload=None, result=None):
        body = b"" if payload is None else json.dumps(payload).encode()
        Path(f"request{len(methods)}").write_bytes(body)
        methods.append(name)
        expected.append((name, result))

    call("media.open", {
        "contract": "video-repair/2", "width": 3840, "height": 2160,
        "format": 0x80000, "flags": 9, "fps": 60, "detail": 500,
    }, 1)
    call("media.repair.capabilities", result={
        "backend": "vulkan", "deadline_swap": True, "vulkan_fsr": True,
    })
    rows = Path("repair/events.tsv").read_text().splitlines()
    if len(rows) != 310:
        raise AssertionError("incomplete direct C reference")
    for line in rows:
        (transition, i, stamp, arrival, previous, decode, observe, run,
         phase, target, period, fraction, earliest, wait, stall) = (
            float(word) if pos in (11, 14) else int(word)
            for pos, word in enumerate(line.split())
        )
        if i == 1:
            call("media.reset")
        call("media.metadata", {
            "tags": [i, stamp, 1, 1], "receive_us": arrival - 2000,
            "reassembled_us": arrival, "decode_submit_us": arrival + 100,
        })
        call("media.repair.plan", {
            "id": i, "epoch": 1, "now_us": arrival + 420, "previous_target_us": previous,
            "decoded_us": arrival + 410, "refresh_us": 8333, "adaptive": True,
            "predict": bool(transition), "gpu_decode_us": decode, "observe_only": bool(observe),
        }, {
            "reconstructed": bool(run), "rtp": phase, "target_us": target,
            "source_period_us": period, "fraction": fraction, "earliest_us": earliest,
            "stall": {"wait_us": wait, "fraction": stall} if wait else None,
        })
    call("media.close")
    return methods, expected


def as_native(value):
    # JSON uses decimal fractions. Round each shape to the declared C float,
    # then compare the resulting bits without a tolerance or score threshold.
    if isinstance(value, dict) and "fraction" in value:
        value["fraction"] = struct.pack("<f", value["fraction"]).hex()
        as_native(value.get("stall"))
    return json.dumps(value, sort_keys=True)


def main():
    methods, expected = prepare()
    replay = subprocess.run(
        [*sys.argv[1:], "native", *methods], stdout=subprocess.PIPE, timeout=60,
    )
    if replay.returncode:
        raise RuntimeError(f"repair replay failed with status {replay.returncode}")
    trace = io.BytesIO(replay.stdout)
    for number, (name, result) in enumerate(expected, start=1):
        method, length = trace.readline().split()
        value = json.loads(trace.read(int(length)))
        if method.decode() != name or as_native(value) != as_native(result):
            raise AssertionError(f"repair event {number}, expected {name} {result}, "
                                 f"received {method!r} {value}")
    if trace.read():
        raise AssertionError("unexpected trailing repair data")
    if report := os.environ.get("STREAMING_REPAIR_REPORT"):
        with Path(report).open("w", encoding="utf-8") as out:
            for method in methods:
                print("native", method, "ok", file=out, sep="\t")
    print("310 Vulkan repair decisions matched the same provider called directly from C")


if __name__ == "__main__":
    main()

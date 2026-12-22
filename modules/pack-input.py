"""Assemble one client.input release. Omitted parts use the bundled implementation."""
import argparse
from pathlib import Path
import struct

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("output", type=Path)
parts = ["keys", "desktop", "controller", "xinput"]
for part in parts:
    parser.add_argument("--"+part, type=Path)
args = parser.parse_args()
payload = bytearray(b"INPUT01\n")
for name in parts:
    path = getattr(args, name)
    data = path.read_bytes() if path else b""
    if path and not data:
        parser.error("empty "+name)
    payload.extend(struct.pack("<I", len(data)))
    payload.extend(data)
if len(payload) <= 24 or len(payload) > 128 << 20:
    parser.error("expected a nonempty input package up to 128 MiB")
args.output.write_bytes(payload)

#!/usr/bin/env python3
"""Feed independent providers directly through the public backend, with no paired PC."""
import argparse
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[2]
if os.name == "nt":
    SHARED, SUFFIX = ["-shared"], ".dll"
elif sys.platform == "darwin":
    SHARED, SUFFIX = ["-dynamiclib"], ".dylib"
else:
    SHARED, SUFFIX = ["-shared", "-fPIC", "-Wl,-z,defs"], ".so"


def main(backend=None):
    if not __debug__:
        raise SystemExit("Run this test with Python assertions enabled")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", type=Path, default=backend,
                        help="client executable exposing the SDK commands")
    parser.add_argument("--runner", type=Path, help="optional cross-target executable wrapper")
    args = parser.parse_args()
    cargo_target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "examples/client/target"))
    name = "standalone-client.exe" if os.name == "nt" else "standalone-client"
    backend = (args.backend or cargo_target / "debug" / name).resolve(strict=True)
    cc = os.environ.get("CC", "gcc" if os.name == "nt" else "cc")
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        player = ([args.runner.resolve()] if args.runner else []) + [shutil.copy2(backend, root)]
        (root / "portable.dat").touch()
        target = root / "payload"
        env = dict(os.environ, HOME=temp, XDG_CONFIG_HOME=temp, M7_TEST_OUTPUT=str(target))
        lib = root / "core-plugins"
        lib.mkdir()
        # Isolate the same public header set a distributor would ship.
        shutil.copytree(ROOT / "client/include", root / "include")
        for slot in ("audio-output", "data-output"):
            name = f"core.{slot}.sample"
            (lib / f"{slot}.json").write_text(json.dumps(
                dict(id=name, contract=f"{slot}/1", name="Test output")))
            subprocess.run([cc, "-std=c11", *SHARED, "-Wall", "-Wextra", "-Werror",
                            "-I" + str(root / "include"), f'-DSLOT="{slot}"',
                            ROOT / "runtime/native/tests/data_output.c", "-o", lib / f"{name}{SUFFIX}"], check=True)

        def run(*args, wire=b"", fail=None, **extra):
            r = subprocess.run([*player, *args], cwd=root, env=dict(env, **extra), input=wire,
                               timeout=10, capture_output=True)
            if fail:
                assert r.returncode > 0 and fail in r.stderr, r
                assert b'"complete":true' not in r.stdout
            else:
                assert r.returncode == 0, r.stderr
            return r.stdout

        assert b"checked 2 package media providers" in run("plugins", "check-media")
        run("plugins", "check-media", fail=b"short extended", M7_SHORT_VIEW="1")
        run("plugins", "check-media", fail=b"missing data callback", M7_NO_SUBMIT="1")
        run("data-stream-v1", "unknown", fail=b"expected audio-output")
        data = bytes(range(256)) * 1201
        for slot, descriptor, records in [
            ("audio-output", dict(encoding="pcm_f32le", channels=12, rate=192000,
                                  frame_bytes=48, speaker_mask=4095), [struct.pack("<12f", *range(12))*4096]),
            ("audio-output", dict(encoding="pcm_f32le", channels=300, rate=768000,
                                  frame_bytes=1200, layout="object-order"), [data[:120000]]),
            ("data-output", dict(encoding="test/custom", attributes={"scale": [1, 7]}), [data, b"\0end"]),
            ("data-output", dict(encoding="test/large-frame", frame_bytes=len(data)), [data]),
        ]:
            target.write_bytes(b"")
            header = json.dumps(descriptor).encode()
            # Check the ready reply before writing anything else.
            with subprocess.Popen([*player, "data-stream-v1", slot], cwd=root, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:
                p.stdin.write(header+b"\n")
                p.stdin.flush()
                assert json.loads(p.stdout.readline()) == {"ready": True}
                for record in records:
                    p.stdin.write(struct.pack(">Q", len(record))+record)
                p.stdin.write(bytes(8))
                p.stdin.close()
                assert json.loads(p.stdout.readline()) == {"complete": True}
                assert p.wait(timeout=10) == 0
            assert target.read_bytes() == header + b"".join(records) + b"END"

        header = b'{"encoding":"test/custom"}\n'
        for wire, error in [
            (header + struct.pack(">Q", 2**64-1) + data, b"failed to fill"),
            (header + struct.pack(">Q", 1) + b"z", b"failed to fill"),
            (b'{"encoding":"test/decline"}\n', b"declined"),
            (b'{"encoding":"test/a","frame_bytes":3}\n'+struct.pack(">Q",4), b"incomplete frame"),
            (b'{"encoding":"a","channels":2,"speaker_mask":1}\n', b"invalid stream"),
            (b"x"*65537 + b"\n", b"oversized"),
        ]:
            target.write_bytes(b"")
            run("data-stream-v1", "data-output", wire=wire, fail=error)
            assert not target.read_bytes().endswith(b"END")
        run("data-stream-v1", "audio-output", wire=header, fail=b"invalid stream")
        print("Public data stream passed, including 12/300 channels, custom metadata, fragmentation and refusal.")


if __name__ == "__main__":
    main()

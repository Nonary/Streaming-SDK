"""Exercise independent input selection from a fork with no app dependencies."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from publish import publish


def test(root, exe):
    key = root / "test.key"
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
    der = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "der"])
    config = root / "modules.json"
    config.write_text(json.dumps({n: dict(key=der[-32:].hex(), repository=str(root/n))
                                  for n in ("client.input", "host.input")}))
    env = dict(os.environ, STREAMING_MODULES=str(config))

    def run(action, name, ok=True):
        result = subprocess.run([exe, action, name], env=env, capture_output=True, text=True)
        assert (result.returncode == 0) == ok and result.returncode >= 0, result
        return result.stdout

    for name, abi, rows in [("client.input", "sdl-vk/1", [[4, 66]]),
                            ("host.input", "vk-hid-evdev/1", [[65, 5, 48]])]:
        other = "host.input" if name == "client.input" else "client.input"
        original = run("export", name)
        assert run("active", name) == original
        source = root / "map.json"
        source.write_text(json.dumps(rows))
        publish(root/name, key, source, name, abi, "any", "0.1.1")
        run("check", name)
        assert run("active", name) == original
        run("update", name)
        assert json.loads(run("active", name)) == rows
        assert run("active", other) == run("export", other)
        source.write_text("[]")
        publish(root/name, key, source, name, abi, "any", "0.1.2")
        run("update", name, False)
        assert json.loads(run("active", name)) == rows
        blob, = (root / "modules.installed" / name / "any").glob("?" * 64 + ".json")
        blob.write_text("[]")
        assert run("active", name) == original
        run("rollback", name)
        assert run("active", name) == original
        print(name, "selection, isolation, invalid data, local corruption and fallback passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        test(Path(tmp), Path(sys.argv[1]).resolve())

"""Linux end-to-end check with disposable app copies and a temporary publisher."""
from pathlib import Path
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import tempfile

from publish import publish


def check(root, executable, host, clip, artifacts):
    modules = Path(__file__).resolve().parent
    client = root / "client" / executable.name
    client.parent.mkdir()
    shutil.copy2(executable, client)
    plugins = client.parent / "core-plugins"
    plugins.mkdir()
    names = ("client.input", "host.input", "host.encode", "client.decode",
             "client.vrr", "client.frame-repair")
    key = root / "test.key"
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
    der = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "der"])
    config = root / "modules.json"
    config.write_text(json.dumps({n: dict(key=der[-32:].hex(), repository=str(root/n)) for n in names}))
    env = dict(os.environ, STREAMING_MODULES=str(config), SDL_VIDEODRIVER="dummy",
               SDL_AUDIODRIVER="dummy", HOME=str(root), XDG_CONFIG_HOME=str(root/"cfg"),
               XDG_DATA_HOME=str(root/"data"))
    target = next(line.split()[1] for line in subprocess.check_output(
        ["rustc", "-vV"], text=True).splitlines() if line.startswith("host:"))
    binaries = (host, client) if host else (client,)
    before = [hashlib.sha256(path.read_bytes()).digest() for path in binaries]

    def command(name, action, ok=True):
        exe = host if name.startswith("host.") else client
        result = subprocess.run([exe, "modules", action, name], env=env, cwd=root,
                                capture_output=True, text=True, timeout=30)
        assert (result.returncode == 0) == ok and result.returncode >= 0, result
        return result.stdout

    def exercise(name, exe, *args):
        # glibc logs the actual digest-named shared object loaded by the application.
        result = subprocess.run([exe, *args], cwd=root, env=dict(env, LD_DEBUG="libs"),
                                capture_output=True, text=True, timeout=60)
        path = str(root / "modules.installed" / name / target)
        assert result.returncode == 0 and "calling init: " + path in result.stderr, (
            result.returncode, result.stdout, [s for s in result.stderr.splitlines() if "modules.installed" in s or f"{exe.name}:" in s or "failed" in s][-12:])
        print(name, "loaded and exercised")

    for name, contract, data in [("client.input", "sdl-vk/1", "[[4,66]]"),
                                 ("host.input", "vk-hid-evdev/1", "[[65,5,48]]")]:
        if host is None and name == "host.input":
            continue
        artifact = root / "map.json"
        artifact.write_text(data)
        def release(version, abi=contract, platform="any"):
            publish(root/name, key, artifact, name, abi, platform, version)
        release("0.1.1")
        assert "available" in command(name, "check")
        assert "0.1.0" in command(name, "status")
        assert "0.1.1" in command(name, "update")
        release("0.1.2", "wrong/2")
        command(name, "update", False)
        release("0.1.2", platform="wrong")
        command(name, "update", False)
        release("0.1.2")
        manifest = root/name/"latest.json"
        bad = json.loads(manifest.read_text())
        bad["signature"] = "00"*64
        manifest.write_text(json.dumps(bad))
        command(name, "update", False)
        release("0.1.2")
        (root/name/hashlib.sha256(artifact.read_bytes()).hexdigest()).write_bytes(b"broken")
        command(name, "update", False)
        assert "0.1.1" in command(name, "status")
        release("0.1.2")
        assert "0.1.2" in command(name, "update")
        release("0.1.1")
        command(name, "update", False)
        assert "0.1.1" in command(name, "rollback")
        assert "0.1.0" in command(name, "rollback")
        print(name, "signature, compatibility, corruption, replay and rollback passed")

    for name, contract in [("host.encode", "vibe-ffmpeg/1"), ("client.decode", "ml-ffmpeg/1")]:
        if host is None and name == "host.encode":
            continue
        publish(root/name, key, artifacts/(name+".so"), name, contract, target, "0.1.1")
        command(name, "update")
    if host is not None:
        exercise("host.encode", host, "encode-check", root/"state.sqlite", "--synthetic",
                 "--codec", "h264", "--output", root/"frame.h264")
    exercise("client.decode", client, "video-fixture", clip)
    for name, folder, binding in [("client.vrr", "core-vrr", "video-pacing.json"),
                                  ("client.frame-repair", "core-repair", "video-repair.json")]:
        shutil.copy2(modules/"client"/folder/binding, plugins/binding)
        meta = json.loads((plugins/binding).read_text())
        artifact = artifacts/folder/(meta["id"]+".so")
        shutil.copy2(artifact, plugins)
        publish(root/name, key, artifact, name, meta["contract"], target, "2.0.0")
        command(name, "update")
        exercise(name, client, "plugins", "check-pacing" if name == "client.vrr" else "check-media")
    assert before == [hashlib.sha256(path.read_bytes()).digest() for path in binaries]
    print("Both executable hashes unchanged" if host else "Client executable hash unchanged")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("client", type=Path)
    parser.add_argument("host", type=Path, nargs="?", help="also test an Amaterasu host")
    parser.add_argument("clip", type=Path)
    parser.add_argument("artifacts", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp), args.client.resolve(), args.host.resolve() if args.host else None,
              args.clip.resolve(), args.artifacts.resolve())

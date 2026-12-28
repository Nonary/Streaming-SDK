"""Check signed substitutions for each linked Linux provider in a temporary installation."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT/"modules"))
from publish import publish


def provider(tmp, name, slot, version="1"):
    filename = "stream_provider.c" if slot.endswith("-provider") else "media_provider.c"
    source = (ROOT/"runtime/native/tests"/filename).read_text().replace('"core." SLOT ".test"', f'"{name}"')
    if slot == "video-filter":
        source = (ROOT/"client/examples/levels.c").read_text().replace("core.video-filter.levels", name)
    file = tmp/(name+".so")
    subprocess.run(["cc", "-x", "c", "-", "-std=c11", "-fPIC", "-pthread", "-shared",
                    f"-I{ROOT/'client/include'}", f"-I{ROOT/'runtime/native/tests'}", f'-DSLOT="{slot}"',
                    f'-DVERSION="{version}"', "-o", file],
                   input=source, text=True, check=True)
    return file


def check(tmp, backend, launcher=None):
    exe = tmp/backend.name
    shutil.copy2(backend, exe)
    if launcher:
        shutil.copytree(launcher.parent/"core-plugins", tmp/"core-plugins")
        shutil.copy2(launcher, tmp/launcher.name)
    key = tmp/"test.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
    der = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "der"])
    cfg = tmp/"modules.json"
    # Signed DLL and RCC replacement requires the explicit native profile.
    env = dict(os.environ, STREAMING_MODULES=str(cfg), M7_CORE_SANDBOX="off",
               HOME=str(tmp), QT_QPA_PLATFORM="offscreen", QT_QUICK_BACKEND="software",
               XDG_CONFIG_HOME=str(tmp/"cfg"), XDG_DATA_HOME=str(tmp/"data"))

    cfg.write_text("{}")

    def run(*args):
        return subprocess.check_output([exe, *args], env=env, text=True, timeout=30)

    entries = [line.split() for line in run("modules", "list").splitlines()]
    ids = [row[0] for row in entries]
    assert len(ids) == len(set(ids))
    if launcher:
        assert "core.launcher-ui" in ids, "Missing launcher module in the supplied Qt package"
    assert {"client.input", "client.render", "client.audio", "client.decode", "client.redirection"} <= set(ids)
    assert not {"core.sdl-desktop", "core.sdl-gamepad", "core.opus-sdl", "core.stereo-worker"} & set(ids)
    policies = {"client.hud", "client.input-policy", "client.launcher-input"}
    assert policies <= set(ids)
    sources = {n: dict(key=der[-32:].hex(), repository=str(tmp/n)) for n in ids}
    cfg.write_text(json.dumps(sources))

    def updater(*args):
        report = json.loads(run("modules", "updater", *args))
        rows = {row["id"]: row for row in report["modules"]}
        assert len(rows) == len(ids) and rows.keys() == set(ids)
        return rows

    # The updater must honor the data-only pin and the keyboard map validator.
    # The same ID later switches to the package contract with native approval.
    mapping = "client.input"
    keys = tmp/"keys.json"
    for data, version in (("[[4,0]]", "6.0.1"), ("[[4,66]]", "6.0.2")):
        keys.write_text(data)
        publish(tmp/mapping, key, keys, mapping, "sdl-vk/1", "any", version)
        row = updater("update", mapping)[mapping]
        if version == "6.0.1":
            assert row["error"] and row["selected"] == row["bundled"], row
        else:
            assert not row["error"] and row["selected"] == version, row
    assert not updater("rollback", mapping)[mapping]["can_rollback"]

    for name, abi, target, _ in entries:
        slot, version = abi.split("/")
        if name == "client.decode" or name in policies:
            # These use dedicated ABIs with their own signed provider tests.
            continue
        identity = {"client.render": "core.sdl-render", "client.audio": "core.opus-sdl"}.get(name, name)
        if name == "client.input":
            file = tmp/"input.bin"
            subprocess.run([sys.executable, ROOT/"modules/pack-input.py", file, "--keys", keys,
                            "--desktop", provider(tmp, "core.sdl-desktop", "desktop-input"),
                            "--controller", provider(tmp, "core.sdl-gamepad", "controller-source")], check=True)
            publish(tmp/name, key, file, name, abi, target, "7.0.1")
            # A legacy data-only signing key cannot authorize native libraries.
            denied = subprocess.run([exe, "modules", "update", name], env=env, capture_output=True)
            assert denied.returncode > 0
            sources[name]["native"] = True
            cfg.write_text(json.dumps(sources))
        elif name == "client.redirection":
            file = tmp/"clipboard.json"
            file.write_text('{"clipboard_max_bytes":1024}')
        elif slot == "launcher-ui":
            file = tmp/"core-plugins/core.launcher-ui.rcc"
        else:
            file = provider(tmp, identity, slot, version)
        publish(tmp/name, key, file, name, abi, target, "7.0.1")
        if name == "client.input" or slot == "launcher-ui":
            row = updater("update", name)[name]
            assert not row["error"] and row["selected"] == "7.0.1", row
        else:
            print(run("modules", "update", name).strip())
        if slot == "launcher-ui":
            file.write_bytes(b"broken")
            # An isolated smoke test only exercises the built-in display shell.
            # The native launch must read the signed RCC while the bundled copy is broken.
            subprocess.run([tmp/launcher.name, "--smoke-test-native"], env=env, timeout=20, check=True)
        elif slot == "host-provider":
            assert name not in run("plugins", "check-media")
            continue
        elif name == "client.input":
            output = run("plugins", "check-media")
            assert "core.sdl-desktop" in output and "core.sdl-gamepad" in output, output
        elif name == "client.redirection":
            assert "7.0.1" in run("modules", "status", name)
        else:
            output = run("plugins", "check-media")
            assert identity in output, output
            if slot == "session-provider":
                assert "core.host-provider.gamestream" in output
                run("modules", "rollback", "core.host-provider.gamestream")
        run("modules", "rollback", name)
        if slot == "launcher-ui":
            lost = subprocess.run([tmp/launcher.name, "--smoke-test-native"], env=env, timeout=20)
            assert lost.returncode == 1, "The broken bundled launcher must fail after rollback"
        if name == "client.input":
            output = run("plugins", "check-media")
            assert "core.sdl-desktop" not in output and "core.sdl-gamepad" not in output


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", type=Path)
    parser.add_argument("--launcher", type=Path, help="Optional Qt executable with a launcher binding and --smoke-test-native")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        check(Path(directory), args.backend, args.launcher)

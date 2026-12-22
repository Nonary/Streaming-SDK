"""Exercise every library using a disposable copy of a Linux package."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

from distribution import digest, release


def test(source, tmp):
    package = tmp/"package"
    shutil.copytree(source, package)
    host = (package/"vibeshine-core").is_file()
    exe = package/("vibeshine-core" if host else "moonlight-7")
    control = "host.input" if host else "client.input"
    entries = json.loads((package/"components.json").read_text())
    key = tmp/"test.pem"
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
    der = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "der"])
    config = tmp/"modules.json"
    config.write_text(json.dumps({name: dict(key=der[-32:].hex(), repository=str(tmp/name))
                                  for name in [control, *(e["id"] for e in entries)]}))
    env = dict(os.environ, STREAMING_MODULES=str(config), HOME=str(tmp))

    def run(action, name):
        result = subprocess.run([exe, "modules", action, name], env=dict(env, LD_DEBUG="libs"),
                                capture_output=True, text=True, timeout=30)
        assert result.returncode == 0, result.stderr[-1500:]
        return result

    def snapshot():
        return {p: digest(p) for p in [exe, package/"streaming-runtime", *(package/"active").iterdir()]}

    run("status", control)
    baseline = snapshot()
    for entry in entries:
        name = entry["id"]
        active = package/"active"/entry["file"]
        candidate = tmp/entry["file"]
        subprocess.run(["objcopy", "--add-section", ".test="+str(package/"components.json"),
                        package/"bundled"/entry["file"], candidate], check=True)
        assert digest(candidate) != baseline[active]
        release(argparse.Namespace(package=package, directory=tmp/name, key=key, artifact=candidate,
                                   module=name, version="0.1.1"))
        assert "available" in run("check", name).stdout
        run("update", name)
        assert "0.1.1" in run("status", name).stdout
        assert "calling init: "+str(active) in run("status", control).stderr
        assert snapshot() == {**baseline, active: digest(candidate)}
        run("rollback", name)
        run("status", control)
        assert snapshot() == baseline
        print(name, "loaded and rolled back", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", type=Path, nargs="+")
    for source in parser.parse_args().package:
        with tempfile.TemporaryDirectory() as directory:
            test(source, Path(directory))

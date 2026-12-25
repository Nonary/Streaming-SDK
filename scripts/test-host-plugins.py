"""Build an existing host from only the public SDK host sources."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]


def check(root, args):
    def run(*command):
        subprocess.run(command, cwd=root, check=True)

    # Leave application code, client runtime, platform codecs and the other
    # SDK modules out. An accidental relative include must fail this build.
    for folder in ("host", "host-plugins", "modules/host/layers/src", "examples/host-plugins"):
        shutil.copytree(ROOT / folder, root / folder,
                        ignore=shutil.ignore_patterns("target", "node_modules", "__pycache__", ".git"))
    example = root / "examples/host-plugins"
    manifest = example / "Cargo.toml"
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version=1", "--manifest-path", manifest], cwd=root
    ))
    packages = {item["id"]: item for item in metadata["packages"]}
    binary = packages[metadata["resolve"]["root"]]
    if [dep["name"] for dep in binary["dependencies"]] != ["streaming-host-plugins"]:
        raise RuntimeError("the standalone host must depend only on the SDK manager")
    local = {p["name"] for p in packages.values() if p["source"] is None}
    expected = {binary["name"], "streaming-host-plugins", "streaming-host-services",
                "vibeshine-sdk", "vibeshine-network-reporting"}
    if local != expected:
        raise RuntimeError(f"unexpected host dependency graph {local}")
    print("Standalone host source packages", sorted(local), flush=True)
    run("cargo", "run", "--locked", "--manifest-path", manifest)
    run("cargo", "run", "--locked", "--manifest-path", manifest, "--example", "desktop")
    debug = Path(metadata["target_directory"]) / "debug"
    if args.ffmpeg:
        host = debug / (binary["name"] + (".exe" if os.name == "nt" else ""))
        run(sys.executable, example / "verify_h264.py", host)
    if args.c:
        run("cargo", "build", "--locked", "--manifest-path", root / "host-plugins/Cargo.toml",
            "--target-dir", debug.parent, "-p", "streaming-host-plugins-c")
        capi = root / "host-plugins/capi"
        suffix = "dylib" if sys.platform == "darwin" else "so"
        library = debug / f"libstreaming_host_plugins_c.{suffix}"
        cc = os.environ.get("CC", "cc")
        cxx = os.environ.get("CXX", "c++")
        for name, compiler, flags, source in (
            ("c-host", cc, ["-std=c11"], "standalone_host.c"),
            ("c-operation", cc, ["-std=c11"], "owner_operation.c"),
            ("cpp-operation", cxx, ["-x", "c++", "-std=c++17", "-pthread"], "owner_operation.c"),
        ):
            run(compiler, *flags, "-Wall", "-Wextra", "-Werror", "-pedantic",
                "-I", capi / "include", capi / "tests" / source, "-L", debug,
                "-lstreaming_host_plugins_c", f"-Wl,-rpath,{debug}", "-o", root / name)
            run(root / name, root / (name + ".db"))
        run(sys.executable, capi / "tests/signed_updates.py", library)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ffmpeg", action="store_true", help="also check H.264 over loopback TCP")
    parser.add_argument("--c", action="store_true", help="also check the C ABI with a Unix compiler and OpenSSL 3")
    with tempfile.TemporaryDirectory(prefix="standalone-plugin-host-") as directory:
        check(Path(directory).resolve(), parser.parse_args())

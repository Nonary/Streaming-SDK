"""Assemble the modular Linux distribution and publish compatible component builds."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from publish import publish

HERE = Path(__file__).resolve().parent
HOST = {
    "host.apollo": "vibeshine_apollo",
    "host.remote-sessions": "vibeshine_remote_sessions",
    "host.redirection": "streaming_redirection",
    "host.input": "vibeshine_input_devices",
    "host.audio": "vibeshine_audio",
    "host.display": "vibeshine_display_engine",
    "host.steam": "vibeshine_steam_library",
    "host.encode": "vibeshine_encode",
}


def output(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def digest(file):
    return hashlib.sha256(file.read_bytes()).hexdigest()


def client_target(source, package, binary):
    """Pick a workspace binary, preserving the name chosen by the consumer."""
    metadata = json.loads(output("cargo", "metadata", "--no-deps", "--format-version=1",
                                 "--locked", "--offline", cwd=source))
    members = metadata["workspace_members" if package or binary else "workspace_default_members"]
    candidates = []
    for member in metadata["packages"]:
        if member["id"] not in members or package and package != member["name"]:
            continue
        selected = binary or member.get("default_run")
        for target in member["targets"]:
            if "bin" in target["kind"] and (not selected or target["name"] == selected):
                candidates.append((member["name"], target["name"]))
    if len(candidates) != 1:
        choices = ", ".join(f"{pkg}/{name}" for pkg, name in candidates) or "none"
        raise ValueError(f"expected one client binary, found {choices}. Select with --package and --bin")
    if candidates[0][1] in {"streaming-runtime", "active", "bundled", "core-plugins"}:
        raise ValueError(f"{candidates[0][1]} is reserved by the distribution")
    return candidates[0]


def stage_host(src, build, profile, cargo):
    # Never modify a checkout's Cargo workspaces, toolchain or ordinary build.
    staging = build / "source"
    staging.mkdir(parents=True, exist_ok=True)
    for path in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(src/path, staging/path)
    for name in ("crates", "src", "sdk/host", "sdk/modules", "tools/invariant-lints"):
        if (staging/name).exists():
            # Only the private staging tree created by this command is disposable.
            raise ValueError("use a fresh staging directory")
        shutil.copytree(src/name, staging/name, ignore=shutil.ignore_patterns(
            "target", ".git", "node_modules", "__pycache__"))
    sdk = staging / "sdk"
    # One shared SDK owns common dependency instances. Cargo rejects duplicate
    # copies of a dependency across Rust dylibs.
    for manifest in [sdk/"host/Cargo.toml", sdk/"modules/redirection/Cargo.toml", *(sdk/"modules/host").glob("*/Cargo.toml")]:
        if manifest.parent.name in {"layers", "desktop-clipboard", "encode-pyrowave", "encode-truehdr", "virtual-screen"}:
            continue
        with manifest.open("a") as f:
            f.write('\n[lib]\ncrate-type = ["dylib"]\n')
    manifest = sdk/"host/Cargo.toml"
    manifest.write_text(manifest.read_text().replace("[dependencies]", """[dependencies]
streaming-updates = { path = "../modules/updates" }
libloading = "0.8.9"
libc = "0.2"
image = { version = "0.25.10", default-features = false, features = ["png", "jpeg", "webp"] }""", 1))
    with (sdk/"host/src/lib.rs").open("a") as f:
        for dep in ("streaming_updates", "libloading", "libc", "image"):
            f.write(f"\nextern crate {dep};\n")
    env = dict(os.environ, CARGO_TARGET_DIR=str(build.parent/"cargo"), RUSTFLAGS="-C prefer-dynamic",
               CARGO_PROFILE_RELEASE_LTO="false")
    flags = ["--release"] if profile == "release" else []
    # Materialize the platform archive for functions inlined into the final binary.
    result = output(*cargo, "build", *flags, "--offline", "-p", "vibeshine-core",
                    "--message-format=json-render-diagnostics", cwd=staging, env=env)
    directories = [Path(msg["out_dir"]) for msg in map(json.loads, result.splitlines())
                   if msg.get("reason") == "build-script-executed" and "#aws-lc-sys@" in msg["package_id"]]
    archive, = [p for directory in directories for p in directory.glob("libaws_lc_*_crypto.a")]
    subprocess.run([*cargo, "rustc", "--offline", "--locked", *flags, "-p", "vibeshine-host",
                    "--bin", "vibeshine-core", "--", "-C", f"link-arg={archive}"],
                   cwd=staging, env=env, check=True)
    target = build.parent/"cargo"/profile
    return target/"vibeshine-core", {
        key: target/f"lib{stem}.so" for key, stem in HOST.items()
    }, [target/"libvibeshine_sdk.so", *Path(output("rustc", "--print", "target-libdir")).glob("libstd-*.so")]


def assemble(root, exe, providers, support, launcher):
    root.mkdir(parents=True, exist_ok=False)
    (root/"active").mkdir()
    (root/"bundled").mkdir()
    backend = root/"streaming-runtime"
    shutil.copy2(exe, backend)
    shutil.copy2(launcher, root/exe.name)
    for path in support:
        shutil.copy2(path, root/path.name)
    # Search only the distribution, never the working directory or plugin feeds.
    subprocess.run(["patchelf", "--force-rpath", "--set-rpath", "$ORIGIN/active:$ORIGIN", backend], check=True)
    base = hashlib.sha256(output("rustc", "-vV").encode())
    for path in [backend, *support, *providers.values()]:
        base.update(bytes.fromhex(digest(path)))
    contract = "distribution/2/" + base.hexdigest()
    components = []
    for name, path in providers.items():
        shutil.copy2(path, root/"bundled"/path.name)
        shutil.copy2(path, root/"active"/path.name)
        components.append(dict(id=name, file=path.name, contract=contract,
                               bundled="0.1.0", digest=digest(path)))
    (root/"components.json").write_text(json.dumps(components, indent=2)+"\n")
    check_links(root)


def check_links(root):
    result = output("ldd", "-r", root/"streaming-runtime", stderr=subprocess.STDOUT,
                    env=dict(os.environ, LC_ALL="C", LD_LIBRARY_PATH=""))
    if "not found" in result or "undefined symbol" in result:
        raise ValueError(result)
    for path in (root/"active").iterdir():
        if str(path) not in result:
            raise ValueError(f"unused provider {path.name}")


def release(args):
    root = args.package.resolve()
    entry, = [c for c in json.loads((root/"components.json").read_text()) if c["id"] == args.module]
    original = root/"bundled"/entry["file"]
    if args.artifact.name != original.name or digest(original) != entry["digest"]:
        raise ValueError("wrong component filename or damaged baseline")
    if args.module in HOST:
        def compiler(lib):
            comments = output("readelf", "-p", ".comment", lib, env=dict(os.environ, LC_ALL="C"))
            versions = set(re.findall(r"rustc version .+", comments))
            if len(versions) != 1:
                raise ValueError("missing or ambiguous Rust toolchain identity")
            return versions
        if compiler(original) != compiler(args.artifact):
            raise ValueError("incompatible Rust toolchain")
    # Link-check against the *original* consumer and all original peers before
    # signing. Only use trusted build output here. Never run downloaded files.
    with tempfile.TemporaryDirectory() as tmp:
        trial = Path(tmp)
        shutil.copytree(root/"bundled", trial/"active")
        for file in root.iterdir():
            if file.is_file():
                shutil.copy2(file, trial/file.name)
        replacement = trial/"active"/entry["file"]
        shutil.copy2(args.artifact, replacement)
        check_links(trial)
        target = re.search(r"^host: (.+)$", output("rustc", "-vV"), re.M)[1]
        publish(args.directory, args.key, replacement, args.module, entry["contract"], target, args.version)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    actions = parser.add_subparsers(dest="action", required=True)
    build = actions.add_parser("build")
    build.add_argument("app", choices=["host", "client"])
    build.add_argument("source", type=Path)
    build.add_argument("package", type=Path)
    build.add_argument("--target-dir", type=Path, required=True)
    build.add_argument("--debug", action="store_true")
    build.add_argument("--package", dest="client_package", metavar="NAME",
                       help="client Cargo package in a multi-package workspace")
    build.add_argument("--bin", dest="client_bin", metavar="NAME",
                       help="client executable target in a multi-binary package")
    sign = actions.add_parser("publish")
    for field in ("package", "directory", "key", "artifact"):
        sign.add_argument(field, type=Path)
    sign.add_argument("module", choices=[*HOST, "client.transport", "client.decode", "client.render"])
    sign.add_argument("version")
    args = parser.parse_args()
    if args.action == "publish":
        return release(args)
    profile = "debug" if args.debug else "release"
    source = args.source.resolve()
    if args.app == "client":
        try:
            package, binary = client_target(source, args.client_package, args.client_bin)
        except ValueError as error:
            parser.error(str(error))
    elif args.client_package or args.client_bin:
        parser.error("--package and --bin apply only to client builds")
    build = args.target_dir.resolve()
    build.mkdir(parents=True, exist_ok=True)
    cargo = ["codex-project-build", "cargo"] if args.app == "host" and shutil.which("codex-project-build") else ["cargo"]
    flags = [] if args.debug else ["--release"]
    subprocess.run([*cargo, "build", "--locked", "--offline", *flags, "-p", "streaming-updates",
                    "--bin", "streaming-launch", "--target-dir", build/"launcher"], cwd=HERE, check=True)
    launcher = build/"launcher"/profile/"streaming-launch"
    if args.app == "host":
        with tempfile.TemporaryDirectory(dir=build) as temp:
            runtime = stage_host(source, Path(temp), profile, cargo)
            assemble(args.package.resolve(), *runtime, launcher)
    else:
        target = build/"client"
        env = dict(os.environ, STREAMING_COMMON_LIBRARY=str(target/profile/"libmoonlight-common-c.so"))
        # Cargo does not forward link arguments from a library dependency.
        # Export callbacks on the final binary without requiring an app build script.
        exports = (HERE/"client-exports.txt").read_text().splitlines()
        subprocess.run([*cargo, "rustc", "--locked", "--offline", *flags, "-p", package,
                        "--bin", binary, "--target-dir", target, "--",
                        *(f"-Clink-arg=-Wl,--export-dynamic-symbol={symbol}" for symbol in exports)],
                       cwd=source, env=env, check=True)
        assemble(args.package.resolve(), target/profile/binary,
                 {"client.transport": Path(env["STREAMING_COMMON_LIBRARY"]),
                  "client.decode": target/profile/"libstreaming_decode.so",
                  "client.render": target/profile/"libstreaming_render.so"}, [], launcher)
        for folder in ("core-vrr", "core-repair"):
            subprocess.run(["cmake", "-S", HERE/"client"/folder, "-B", build/folder,
                            "-DCMAKE_BUILD_TYPE=Release", "-DBUILD_TESTING=OFF"], check=True)
            jobs = os.environ.get("CMAKE_BUILD_PARALLEL_LEVEL", "4")
            subprocess.run(["cmake", "--build", build/folder, "--parallel", jobs], check=True)
            subprocess.run(["cmake", "--install", build/folder, "--prefix", args.package.resolve()],
                           check=True)


if __name__ == "__main__":
    main()

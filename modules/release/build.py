"""Build unsigned core modules from an application release checkout. Run at its root."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

MODULES = Path(__file__).resolve().parents[1]
LINUX = "x86_64-unknown-linux-gnu"
WINDOWS = "x86_64-pc-windows-msvc"
MINGW = "x86_64-pc-windows-gnu"
MAC = ("aarch64-apple-darwin", "x86_64-apple-darwin")


# Keep the Qt resource timestamps independent of checkout time. Use a fixed
# epoch even across different commits when all of the inputs are identical.
EPOCH = "1000000000"


def rust_flags(target):
    if target == WINDOWS:
        return ["-C", "link-arg=/Brepro"]
    if target == MINGW:
        return ["-C", "link-arg=-Wl,--no-insert-timestamp"]
    if target in MAC:
        # Without an install name, ld embeds the random temporary output path.
        return ["-C", "link-arg=-Wl,-install_name,@rpath/client.input.policy.dylib",
                "-C", "link-arg=-Wl,-no_uuid"]
    return []


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def cargo_example(target, crate, name, *flags, manifest=MODULES / "Cargo.toml"):
    # Use Cargo's actual artifact, including when a CI cache changes the target directory.
    env = os.environ.copy()
    if target in (WINDOWS, MINGW):
        options = rust_flags(target)
        if target == MINGW:
            # Match the packaged host. MinGW can reorder private COFF symbols
            # across clean builds even when every loaded section is identical.
            # Remove them at link time, before hashing and signing the DLL.
            options += ["-C", "strip=symbols"]
        env["CARGO_TARGET_" + target.upper().replace("-", "_") + "_RUSTFLAGS"] = " ".join(options)
    results = subprocess.check_output([
        "cargo", "build", "--manifest-path", manifest, "--release", "--locked",
        "--target", target, "-p", crate, "--example", name, *flags,
        "--message-format=json-render-diagnostics",
    ], text=True, env=env)
    extension = ".dll" if target in (WINDOWS, MINGW) else ".so"
    artifact, = [Path(path) for record in map(json.loads, results.splitlines())
                 if record["reason"] == "compiler-artifact" and record["target"]["name"] == name
                 for path in record["filenames"]
                 if path == record["executable"] or path.endswith(extension)]
    return artifact


def video(source, file, target, scratch):
    build = scratch / f"{source}-{target}"
    flags = []
    if target == WINDOWS:
        flags = ["-G", "Visual Studio 17 2022", "-A", "x64", "-DCMAKE_C_STANDARD=11",
                 "-DCMAKE_SHARED_LINKER_FLAGS=/Brepro"]
    elif target == MINGW:
        flags = ["-G", "Ninja", "-DCMAKE_C_COMPILER=gcc", "-DCMAKE_C_STANDARD=11",
                 "-DCMAKE_SHARED_LINKER_FLAGS=-Wl,--no-insert-timestamp"]
    run("cmake", "-S", MODULES / "client" / source, "-B", build,
        "-DCMAKE_BUILD_TYPE=Release", "-DBUILD_TESTING=OFF", *flags)
    run("cmake", "--build", build, "--config", "Release", "--parallel", "2")
    run("cmake", "--install", build, "--config", "Release", "--prefix", build / "install")
    return build / "install/core-plugins" / (file + (".so" if target == LINUX else ".dll"))


def client_workers(target, scratch):
    # Windows GNU and MSVC hosts speak the same byte protocol. Both run
    # a self-contained x64 worker, never a DLL linked to the viewer CRT.
    if target not in (LINUX, WINDOWS):
        return
    platform = MINGW if target == WINDOWS else target
    modules = json.loads(Path("updates/channels.json").read_text())["modules"]
    for entry in modules:
        name = entry["id"]
        if entry["contract"] != "client-worker/3" or platform not in entry["targets"]:
            continue
        owner = "core." + name.removeprefix("client.worker.")
        env = dict(os.environ, STREAMING_WORKER_ROLE=owner)
        if platform == MINGW:
            env["CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS"] = " ".join(rust_flags(platform))
        results = subprocess.check_output([
            "cargo", "build", "--manifest-path", MODULES.parent / "runtime/Cargo.toml",
            "--release", "--locked", "--target", platform, "-p", "streaming-client-core-worker",
            "--features", "worker-image,multiseat", "--message-format=json-render-diagnostics"
        ], env=env, text=True)
        image, = [Path(r["executable"]) for r in map(json.loads, results.splitlines())
                  if r["reason"] == "compiler-artifact" and r["executable"]
                  and r["target"]["name"] == "streaming-client-core-worker"]
        # Snapshot before Cargo replaces the output with the next role.
        package = scratch / (name + ".worker")
        package.write_bytes(f"STCORE03\n{owner}\n".encode() + image.read_bytes())
        yield name, platform, package
        if platform == MINGW:
            yield name, WINDOWS, package


def client(target, scratch):
    # This provider imports exactly the policy compiled into the player.
    platforms = (WINDOWS, MINGW) if target == WINDOWS else (target,)
    for platform in platforms:
        if platform == MINGW and subprocess.check_output(
                ["gcc", "-dumpmachine"], text=True).strip() != "x86_64-w64-mingw32":
            raise ValueError("expected x86_64 MinGW GCC on PATH")
        suffix = ".so" if platform == LINUX else ".dylib" if platform in MAC else ".dll"
        policy = scratch / ("input_policy-" + platform + suffix)
        run("rustc", "--edition=2024", "--crate-type=cdylib", "--target", platform,
            "-O", *rust_flags(platform), "sdk/modules/client/input/provider.rs", "-o", policy)
        yield "client.input.policy", platform, policy
        if platform not in MAC:
            yield "client.video.repair", platform, video(
                "core-repair", "core.video-repair.fsr3", platform, scratch)
    yield from client_workers(target, scratch)
    if target == LINUX:
        libexec = subprocess.check_output(["qmake6", "-query", "QT_INSTALL_LIBEXECS"],
                                          text=True).strip()
        scene = scratch / "client.launcher.ui.rcc"
        run(Path(libexec) / "rcc", "--binary", "--no-compress", "ui/windows/ui.qrc", "-o", scene)
        yield "client.launcher.ui", target, scene
        yield "client.video.pacing", target, video("core-vrr", "core.vrr", target, scratch)
        run("qmake6", MODULES.parent / "client/qt/launcher_input.pro", "CONFIG+=release",
            cwd=scratch)
        run("make", "-j2", cwd=scratch)
        yield "client.launcher.input", target, scratch / "libstreaming_launcher_input.so"


def host(target, scratch):
    if target == LINUX:
        yield from host_seat(target, scratch)
    yield from host_platform(target, scratch)


def host_platform(target, scratch):
    if target == LINUX:
        # Build the stock console and export the bundled keyboard map, never a local selection.
        web = scratch / "web"
        shutil.copytree("web", web, ignore=shutil.ignore_patterns(
            "node_modules", "dist", "test-results", "playwright-report", ".env.local", ".env.*.local"))
        run("npm", "ci", "--no-audit", "--no-fund", cwd=web)
        run("npm", "run", "build", cwd=web)
        console = scratch / "console.web"
        run(sys.executable, "-B", MODULES / "web-console/pack.py", web / "dist", console)
        yield "host.management.console", "any", console
        binary = cargo_example(target, "streaming-input", "input-map")
        keyboard = scratch / "host.input.devices.json"
        keyboard.write_bytes(subprocess.check_output([binary, "export", "host.input.devices"]))
        yield "host.input.devices", "any", keyboard
    # The packaged Windows host is GNU; independent hosts can use MSVC.
    # Build each target, never relabel a DLL built for the other toolchain.
    for platform in ((WINDOWS, MINGW) if target == WINDOWS else (target,)):
        yield from host_native(platform)


def host_seat(target, scratch):
    if target != LINUX:
        raise ValueError("the seat worker requires Linux")
    worker = cargo_example(target, "streaming-host-runtime", "linux_seat_worker",
                           manifest=MODULES.parent / "host-runtime/Cargo.toml")
    if subprocess.check_output([worker, "--contract"], timeout=15).strip() != b"STREAMING_LINUX_SEAT_WORKER_V1":
        raise ValueError("wrong Linux seat worker contract")
    yield "host.session.seats", target, worker


def host_native(target):
    # Linking the host updater into the converter changes the Linux exception
    # table on unrelated updater edits. Keep the converter independent.
    yield "host.input.pointer", target, cargo_example(
        target, "streaming-host-device-output", "pointer_output", "--no-default-features")
    if target in (WINDOWS, MINGW):
        yield "host.input.desktop", target, cargo_example(target, "streaming-host-device-output", "desktop_input")
        yield "host.input.controller", target, cargo_example(target, "streaming-host-device-output", "vhf_port")
        yield "host.video.capture", target, cargo_example(
            target, "streaming-host-windows-capture", "windows_capture",
            manifest=MODULES.parent / "host-runtime/Cargo.toml")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    # Existing distribution workflows pass their product name. Keep the SDK
    # role names as well for independent consumers.
    builders = {"Tsuki": client, "client": client, "Amaterasu": host, "host": host,
                "host-platform": host_platform, "host-seat": host_seat}
    parser.add_argument("app", choices=builders)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    os.environ.update(SOURCE_DATE_EPOCH=EPOCH, QT_RCC_SOURCE_DATE_OVERRIDE=EPOCH, TZ="UTC")
    version = subprocess.check_output(["rustc", "-vV"], text=True)
    target, = [line.removeprefix("host: ") for line in version.splitlines() if line.startswith("host: ")]
    build = builders[args.app]
    if not (target in (LINUX, WINDOWS) or (build is client and target in MAC)
            or (build is host and target == MINGW)):
        parser.error(f"unsupported {args.app} build target {target}")
    if args.output.exists() and any(args.output.iterdir()):
        parser.error("output directory must be empty")
    with tempfile.TemporaryDirectory() as tmp:
        artifacts = list(build(target, Path(tmp)))
        args.output.mkdir(parents=True, exist_ok=True)
        for name, platform, source in artifacts:
            if not source.stat().st_size:
                raise ValueError(f"empty module {name}")
            destination = args.output / f"{name}--{platform}.bin"
            if name == "host.session.seats" and platform == LINUX:
                with destination.open("wb") as out, source.open("rb") as worker:
                    out.write(b"LINUX-SEAT-1\n")
                    shutil.copyfileobj(worker, out)
            else:
                shutil.copyfile(source, destination)
            print(destination)


if __name__ == "__main__":
    main()

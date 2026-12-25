#!/usr/bin/env python3
"""Exercise real package substitutions in a private desktop package."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
NATIVE = ROOT / "runtime/native"
SDK = ROOT / "client"
EXAMPLES = SDK / "examples"
CLIP = ROOT / "runtime/assets/sweep-720p.h264au"
LEVELS = "core.video-filter.levels"
WINDOWS = os.name == "nt"
MACOS = sys.platform == "darwin"
LIBRARY = ".dll" if WINDOWS else ".dylib" if MACOS else ".so"


def test(package, backend, runtime):
    exe = package / backend.name
    shutil.copy2(backend, exe)
    if WINDOWS:
        for dll in (runtime or backend.parent).glob("*.dll"):
            shutil.copy2(dll, package)
        if not (package / "libopus-0.dll").is_file():
            raise ValueError("Pass --runtime with the matching Windows runtime directory")
    (package / "portable.dat").touch()
    directory = package / "core-plugins"
    directory.mkdir()
    report = package / "events"
    env = dict(os.environ, HOME=str(package), XDG_DATA_HOME=str(package / "data"),
               XDG_CONFIG_HOME=str(package / "config"), SDL_VIDEODRIVER="dummy",
               SDL_AUDIODRIVER="dummy", M7_TEST_REPORT=str(report), PYTHONUTF8="1")

    def run(*args, fail="", ok=True):
        result = subprocess.run([exe, *args], cwd=package, timeout=15, encoding="utf-8",
                                capture_output=True, env=dict(env, M7_TEST_FAILURE=fail))
        assert (result.returncode == 0) == ok, (args, fail, result)
        if not ok:
            assert result.returncode > 0, result  # reject a crash
        return result.stdout if ok else result.stderr

    def manage(*args):
        reply = json.loads(run("plugins", "manage", *args).splitlines()[-1])
        assert reply["ok"], reply
        return reply["state"]

    def change(owner, values):
        pages = manage("state")["settings"]["pages"]
        page = next(p for p in pages if p["id"] == owner)
        manage("save-settings", owner, page["revision"], json.dumps(values))

    def video(*args, fail=""):
        text = run("video-fixture", CLIP, *args, fail=fail)
        hashes = re.findall(r"SHA-256: ([0-9a-f]{64})", text)
        assert len(hashes) == 2, text
        return hashes

    def compile_module(name, source, *flags):
        compiler = os.environ.get("CC", "gcc" if WINDOWS else "cc")
        platform = [] if WINDOWS else ["-fPIC", "-pthread"]
        subprocess.run([compiler, "-std=c11", "-O2", "-Wall", "-Wextra",
                        "-Werror", *platform, "-dynamiclib" if MACOS else "-shared", f"-I{SDK / 'include'}", *flags,
                        source, "-o", directory / (name + LIBRARY)], check=True)

    def bind(slot):
        name = f"core.{slot}.test"
        compile_module(name, NATIVE / "tests/media_provider.c", f'-DSLOT="{slot}"')
        (directory / (slot + ".json")).write_text(json.dumps({
            "id": name, "contract": slot + "/1", "name": slot,
            "settings": [{"key": "test", "kind": "choice", "label": "Test",
                          "choices": ["✓", "other"], "default": "✓"}],
        }), encoding="utf-8")

    def events():
        lines = report.read_text().splitlines()
        report.unlink()
        return lines

    # Use a dummy SDL window throughout. The linked Windows renderer requires
    # a real DXGI display, so install the test presenter before the first run.
    if WINDOWS:
        bind("video-render")
    # Compare changes at the decoder and renderer boundaries on the same clip.
    baseline, rendered = video()
    assert baseline == rendered
    assert video("--grayscale")[1] != baseline
    change("core.grayscale", {"strength": 0})
    assert video("--grayscale") == [baseline, baseline]
    compile_module(LEVELS, EXAMPLES / "levels.c")
    shutil.copy2(EXAMPLES / "video-filter.json", directory)
    assert LEVELS in run("plugins", "check-media")
    original, lighter = video()
    assert original == baseline and lighter != original
    frontend = [sys.executable, EXAMPLES / "providers/settings.py", exe, LEVELS]
    edited = subprocess.check_output([*frontend, "--set", "direction=Darker", "--set", "strength=9"],
                                     cwd=package, env=env, encoding="utf-8")
    assert 'direction="Darker"' in edited and "strength=9" in edited
    original, darker = video()
    assert original == baseline and darker not in (original, lighter)
    edited = subprocess.check_output([*frontend, "--set", "enabled=false"],
                                     cwd=package, env=env, encoding="utf-8")
    assert "enabled=false" in edited and "strength=9" in edited
    assert video() == [baseline, baseline]
    manage("install", "moonlight:collection", "moonlight.shadow-lift")
    manage("enable", "moonlight.shadow-lift")
    signed, adjusted = video("--managed-plugins")
    assert signed == baseline and adjusted not in (baseline, lighter, darker)
    subprocess.check_output([*frontend, "--reset"], cwd=package, env=env)
    combined, filtered = video("--managed-plugins")
    assert combined == baseline and filtered not in (baseline, adjusted, lighter)
    print("Linked, signed and native settings changed only the expected frame data.")

    # Two copies of one filter, under IDs of their own. Darkening clips at
    # black, so brightening first or last gives a different picture.
    source = (EXAMPLES / "levels.c").read_text(encoding="utf-8")
    binding = json.loads((EXAMPLES / "video-filter.json").read_text(encoding="utf-8"))
    filters = {}
    for name, direction in (("up", "Lighter"), ("down", "Darker")):
        owner = filters[name] = f"core.video-filter.{name}"
        copy = package / f"{name}.c"
        copy.write_text(source.replace(LEVELS, owner), encoding="utf-8")
        compile_module(owner, copy)
        (directory / f"video-filter.{name}.json").write_text(
            json.dumps(dict(binding, id=owner, name=name)), encoding="utf-8")
        change(owner, {"direction": direction, "strength": 25})
    (directory / "video-filter.json").unlink()
    # Neither knows the other, so the picture stays as it is until the user
    # picks one. Which of them came first does not matter.
    question, = manage("state")["choices"]
    assert question["claim"] == "video-filter" and question["needed"] and not question["active"]
    assert video() == [baseline, baseline]
    results = {}
    for name, owner in filters.items():
        question, = manage("choose", "video-filter", owner)["choices"]
        assert question["active"] == [owner] and not question["needed"]
        original, results[name] = video()
        assert original == baseline
    assert len({baseline, *results.values()}) == 3, results
    if not WINDOWS:
        # A broken draw library must leave the active filter and playback intact.
        draw = directory / "video-draw.zoom.json"
        shutil.copy2(EXAMPLES / "draw/video-draw.zoom.json", draw)
        (directory / f"core.video-draw.zoom{LIBRARY}").write_bytes(b"invalid draw library")
        assert video() == [baseline, results["down"]]
        draw.unlink()
    for name in filters:
        (directory / f"video-filter.{name}.json").unlink()
    if WINDOWS:
        report.unlink()
    shutil.copy2(EXAMPLES / "video-filter.json", directory)
    assert video() == [baseline, lighter]
    print("Two filters that do not know each other: the user picks one, and nothing changes before that.")

    if WINDOWS:
        assert events() == ["video-render opened 0 0", "video-render closed 60 1"]
    else:
        bind("video-render")
    # The same v1 table can request pre-filter timing or use the original
    # metadata alone. The renderer verifies the handshake and each timestamp.
    for mode in ("legacy-renderer", ""):
        assert video(fail=mode) == [baseline, lighter]
        assert events() == ["video-render opened 0 0", "video-render closed 60 1"]
    bind("video-decode")
    bind("controller-source")
    bind("audio-output")
    bind("desktop-input")
    state = manage("state")
    ids = {p["id"] for p in state["providers"]}
    assert not ids.intersection({"core.video-decoder", "core.sdl-render", "core.sdl-gamepad",
                                 "core.opus-sdl", "core.stereo-worker", "core.sdl-desktop"}), ids
    assert "checked 6 package media providers" in run("plugins", "check-media")
    repair = "core.video-repair.fsr3"
    compile_module(repair, NATIVE / "tests/media_provider.c",
                   '-DSLOT="video-repair"', '-DREPAIR_FIXTURE')
    shutil.copy2(ROOT / "modules/client/core-repair/video-repair.json", directory)
    assert "checked 7 package media providers" in run("plugins", "check-media")
    page = next(p for p in manage("state")["settings"]["pages"] if p["id"] == repair)
    assert page["config"] == {"enabled": False}
    # Simulate upgrading in place with 0.3.0's old threshold still pinned.
    binding = directory / "video-repair.json"
    old = json.loads(binding.read_text(encoding="utf-8"))
    old["settings"].append({"key": "threshold_us", "label": "Minimum timing error",
                            "kind": "integer", "min": 500, "max": 8000, "default": 2000})
    binding.write_text(json.dumps(old), encoding="utf-8")
    change(repair, {"enabled": True, "threshold_us": 8000})
    shutil.copy2(ROOT / "modules/client/core-repair/video-repair.json", directory)
    upgraded = next(p for p in manage("state")["settings"]["pages"] if p["id"] == repair)
    assert not upgraded["invalid"] and upgraded["config"] == {"enabled": True}
    assert upgraded["overridden"] == ["enabled"]
    # A new viewer must see an edit from either settings page. A disabled
    # provider must not even reach its entry point, unlike explicit preflight.
    if WINDOWS or sys.platform == "linux":
        required = "the linked Windows DXGI renderer" if WINDOWS else "the built-in Vulkan or SDL OpenGL renderer"
        assert "requires " + required in run("video-fixture", CLIP, ok=False)
        assert "repair" in run("video-fixture", CLIP, fail="repair-short", ok=False)
    for off in ({"enabled": False}, {}):
        change(repair, off)
        saved = next(p for p in manage("state")["settings"]["pages"] if p["id"] == repair)
        assert not saved["invalid"] and saved["config"] == {"enabled": False}
        video(fail="repair-short")
        assert sorted(events()) == sorted([f"{s} {e}" for s in ("video-render", "video-decode")
                                          for e in ("opened 0 0", "closed 60 1")])
    for fault in ("repair-short", "repair-reset", "repair-missing"):
        assert "repair" in run("plugins", "check-media", fail=fault, ok=False)
    assert not report.exists()  # preflight opens no devices
    decoded, shifted = video(fail="skip")
    assert decoded not in (baseline, shifted)
    assert sorted(events()) == sorted([f"{s} {e}" for s in ("video-render", "video-decode")
                                      for e in ("opened 0 0", "closed 60 1")])
    assert "package controller" in run("input-status", fail="legacy-pad")
    assert events() == ["controller-source opened 0 0", "controller-source closed 1 0"]
    for fault in ("battery-short", "battery-missing"):
        assert "controller battery" in run("plugins", "check-media", fail=fault, ok=False)
    assert not report.exists()
    assert "No mapped gamepad" in run("input-status", fail="no-pad", ok=False)
    assert events() == ["controller-source opened 0 0", "controller-source closed 1 0"]
    assert "package controller" in run("input-status")
    assert events() == ["controller-source opened 0 0", "controller-source battery 1 0",
                        "controller-source closed 1 0"]
    subprocess.run([sys.executable, ROOT / "runtime/tests/check-local-audio.py", exe],
                   cwd=package, env=env, check=True, timeout=20)
    assert events() == [f"audio-output {e}" for ch in (2, 6, 8)
                        for e in (f"opened {ch} 0", "closed 2 1")]
    if not WINDOWS:  # additional Unix-only stereo worker
        assert "queued to package output" in run("audio-fixture")
        opened, closed = events()
        assert opened == "audio-output opened 2 0"
        match = re.fullmatch(r"audio-output closed (\d+) 0", closed)
        assert match and 700 <= int(match[1]) <= 800, closed
    print("Replaced decoder, renderer, filter, controller and audio callbacks ran on their owner threads.")

    for fault in ("null", "version", "short", "id", "contract", "missing"):
        assert "incompatible media provider" in run("plugins", "check-media", fail=fault, ok=False)
    assert not report.exists()
    for fault in ("bad_family", "bad_count"):
        assert "invalid controller" in run("input-status", fail=fault, ok=False)
        assert events() == ["controller-source opened 0 0", "controller-source closed 1 0"]
    assert "refused" in run("video-fixture", CLIP, fail="open-video-render", ok=False)
    assert events() == ["video-decode opened 0 0", "video-decode closed 0 0"]
    for fault in ("send", "receive", "submit"):
        assert "returned" in run("video-fixture", CLIP, fail=fault, ok=False)
        assert sorted(" ".join(line.split()[:2]) for line in events()) == sorted(
            f"{s} {e}" for s in ("video-render", "video-decode") for e in ("opened", "closed"))
    # Exercise the worker with independent clock and local feedback sources.
    # The earlier base package must retain its original handshake.
    compile_module("core.audio-output.test", NATIVE / "tests/provider_extensions.c", '-DSLOT="audio-output"')
    for args, options in [([], {}), (["--clock-only"], {"M7_TEST_CLOCK_ONLY": "1"}),
                          (["--pulse-only"], {"M7_TEST_PULSE_ONLY": "1"})]:
        subprocess.run([sys.executable, ROOT / "runtime/tests/check-local-audio.py", exe, "--reports", *args],
                       cwd=package, env=dict(env, **options), check=True, timeout=20)
    if not WINDOWS:
        assert "queued to package output" in run("audio-fixture")
    compile_module("core.audio-output.test", NATIVE / "tests/data_output.c",
                   '-DSLOT="audio-output"', '-DSUFFIX="test"')
    subprocess.run([sys.executable, ROOT / "runtime/tests/check-local-audio.py", exe, "--variable"],
                   cwd=package, env=dict(env, M7_TEST_OUTPUT=str(package / "decoded.pcm")),
                   check=True, timeout=20)
    (directory / "video-decode.json").write_text("{}")
    assert "invalid video-decode binding" in run("video-fixture", CLIP, ok=False)
    assert not report.exists()
    print("Malformed modules, failed starts and runtime errors were rejected with balanced cleanup.")


def main(default_backend):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", type=Path, nargs="?",
                        default=default_backend)
    parser.add_argument("--runtime", type=Path, help="Directory with matching Windows runtime DLLs")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="m7-media-") as work:
        test(Path(work), args.backend, args.runtime)


if __name__ == "__main__":
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "examples/client/target"))
    main(target / "debug" / ("standalone-client.exe" if WINDOWS else "standalone-client"))

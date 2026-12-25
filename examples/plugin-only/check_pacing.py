#!/usr/bin/env python3
"""Test a linked presenter against the SDK plugin library, without a player."""
import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import tempfile

from check import CC, EXT, HERE, MAC, SHARED, WIN, check

OWNER = "core.vrr.presenter"
OTHER = "core.vrr.replacement"
CUSHION = "core.vrr.cushion"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk", type=Path, default=HERE.parents[1])
    parser.add_argument("--library", type=Path, required=True)
    parser.add_argument("--android-runner")
    args = parser.parse_args()
    sdk = args.sdk.resolve(strict=True)
    library = args.library.resolve(strict=True)
    cc = [*CC, "-I", sdk / "client/include"]
    source = HERE / "owner_pacing.c"
    wrappers = sdk / "client/examples/pacing"
    link = [library] if WIN or MAC else ["-L", library.parent, "-l:" + library.name]
    env = os.environ.copy()
    for key in ("STREAMING_MODULES", "STREAMING_MODULAR_CLIENT"):
        env.pop(key, None)
    if WIN:
        env["PATH"] = str(library.parent) + os.pathsep + env["PATH"]
    else:
        link += ["-Xlinker", "-rpath", "-Xlinker", library.parent]
    runner = []
    if args.android_runner:
        env["ANDROID_GUEST_LIBS"] = str(library.parent)
        runner = [args.android_runner]

    with tempfile.TemporaryDirectory(prefix="SDK pacing ") as tmp, ExitStack() as cleanup:
        root = Path(tmp).resolve()
        app = root / ("presenter.exe" if WIN else "presenter")
        sp.check_call([*cc, source, *link, "-o", app])
        data, empty, wrapped, combined = (root / name for name in ("profile", "empty", "wrapper", "both"))
        for folder in (data, empty, wrapped, combined):
            folder.mkdir(0o700)
        # Use the SDK's Cushion source unchanged, declaring compatibility with our policy.
        binding = json.loads((wrappers / "video-pacing.cushion.json").read_text(encoding="utf-8"))
        binding["supports"] = {OWNER: "^1"}
        (wrapped / "video-pacing.cushion.json").write_text(json.dumps(binding), encoding="utf-8")
        sp.check_call([*cc, *SHARED, wrappers / "cushion.c", "-o", wrapped / (CUSHION + EXT)])
        for path in wrapped.iterdir():
            shutil.copyfile(path, combined / path.name)
        replacement = {"id": OTHER, "name": "Replacement", "version": "1.0.0", "contract": "video-pacing/1"}
        (combined / "video-pacing.json").write_text(json.dumps(replacement), encoding="utf-8")
        sp.check_call([*cc, *SHARED, "-DREPLACEMENT", source, "-o", combined / (OTHER + EXT)])
        if not WIN:
            for folder in (empty, wrapped, combined):
                for item in [*folder.iterdir(), folder]:
                    cleanup.callback(item.chmod, item.stat().st_mode & 0o777)
                    item.chmod(0o400 if item.suffix == ".json" else 0o500)

        def run(package, *args):
            result = sp.run([*runner, app, data, package, *args], env=env, timeout=30, capture_output=True)
            check(result.returncode == 0, f"{package.name} {args}: {result.stderr!r}")
            return result.stdout

        def manage(package, *args):
            return json.loads(run(package, *args))["state"]

        def timing(package, expected, *args):
            # Provider count, calls to linked getter, final target and undecorated target.
            actual = tuple(map(int, run(package, *args).split()))
            check(actual == expected, f"{package.name}: expected {expected}, received {actual}")

        timing(empty, (1, 1, 1250, 1250), "--malformed")
        timing(wrapped, (2, 1, 2250, 1250))
        state = manage(wrapped, "state")
        check(not state["choices"], "expected automatic pacing composition")
        pages = {page["id"]: page for page in state["settings"]["pages"]}
        manage(wrapped, "save-settings", OWNER, pages[OWNER]["revision"], '{"lead_us":125}')
        manage(wrapped, "save-settings", CUSHION, pages[CUSHION]["revision"], '{"cushion_us":750}')
        timing(wrapped, (2, 1, 1875, 1125))
        choice, = manage(combined, "state")["choices"]
        check(choice["needed"] and choice["active"] == [OWNER], "default lost its claim")
        timing(combined, (1, 1, 1125, 1125))
        manage(combined, "choose", "video-pacing", OTHER)
        timing(combined, (1, 0, 10000, 10000))
        manage(combined, "choose", "video-pacing", OWNER)
        timing(combined, (2, 1, 1875, 1125))
        print("PASS linked pacing, Cushion, settings, choice, restoration, stack ownership and invalid tables.")


if __name__ == "__main__":
    main()

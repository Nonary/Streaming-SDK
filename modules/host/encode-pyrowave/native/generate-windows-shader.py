#!/usr/bin/env python3
"""Inline the pinned Canary transfer helpers for in-memory D3D compilation."""

import argparse
from pathlib import Path
import re
import subprocess
import sys


REVISION = "b8e976613424391de207a79cc8dc6685f312682f"
SHADER_DIRECTORY = "src_assets/windows/assets/shaders/directx"
INCLUDE = re.compile(r'^[ \t]*#include[ \t]+"(include/[a-z0-9_]+\.hlsl)"[^\n]*\n', re.M)


def expand(checkout: Path, shader: str) -> str:
    source = subprocess.run(
        ["git", "-C", str(checkout), "show", f"{REVISION}:{SHADER_DIRECTORY}/{shader}"],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    return INCLUDE.sub(lambda match: expand(checkout, match[1]), source)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("legacy_vibeshine", type=Path, help="checkout with the pinned Canary commit")
    args = parser.parse_args()
    source = expand(args.legacy_vibeshine, "convert_pyrowave_cs.hlsl")
    sys.stdout.buffer.write(
        (
            "// SPDX-License-Identifier: GPL-3.0-or-later\n"
            f"// Vibeshine Canary {REVISION}.\n"
            "// See generate-windows-shader.py for the upstream path and reproduction.\n\n"
            + source
        ).encode("utf-8")
    )


if __name__ == "__main__":
    main()

"""Exercise the public planar ABI in a disposable Linux package, with or without linked PyroWave."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


def test(executable, root):
    sdk = Path(__file__).resolve().parents[2]
    plugins = root / "core-plugins"
    plugins.mkdir()
    (root / "portable.dat").touch()
    player = shutil.copy2(executable, root)
    fixture = root / "units"
    fixture.write_bytes(b"".join(bytes([0, 0, 0, 1, level]) for level in range(16, 21)))
    library = "core.video-decode.planar"
    subprocess.run([os.environ.get("CC", "cc"), "-std=c11", "-shared", "-fPIC",
                    "-Wall", "-Wextra", "-Werror", "-I", sdk / "client/include",
                    sdk / "runtime/native/tests/planar_provider.c",
                    "-o", plugins / f"{library}.so"], check=True)
    for slot in ("video-decode", "video-filter", "video-render"):
        binding = dict(id=f"core.{slot}.planar", contract=slot + "/1", name="Test " + slot)
        if slot != "video-decode":
            binding["library"] = library
        (plugins / (slot + ".json")).write_text(json.dumps(binding))
    env = dict(os.environ, HOME=str(root), XDG_DATA_HOME=str(root / "data"),
               SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy")
    for profile in ("pyrowave", "pyrowave-444", "pyrowave10-hdr", "pyrowave10-444-hdr"):
        result = subprocess.run([player, "video-fixture", fixture, "--mode=256x256x60",
                                 "--profile=" + profile], env=env, cwd=root,
                                capture_output=True, text=True, timeout=15)
        assert result.returncode == 0, result
        assert "access units 5, decoded 5, submitted 5" in result.stdout, result
        decoded, filtered = re.findall(r"SHA-256: ([0-9a-f]{64})", result.stdout)
        assert decoded != filtered, result
        print(profile, "decoder, filter and renderer passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("player", type=Path)
    with tempfile.TemporaryDirectory(prefix="planar-provider-") as work:
        test(parser.parse_args().player, Path(work))

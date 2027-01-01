"""Build one evergreen Linux executable. Only product-selected files are included."""
from functools import cache
import hashlib
import json
import lzma
from pathlib import Path
import re
import subprocess
import tempfile
import zipfile

HERE = Path(__file__).resolve().parent


@cache
def selector():
    """Publish once per packaging process, with no SDK dependency on the client."""
    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory)
        subprocess.run(["dotnet", "publish", HERE / "selector/Selector.csproj",
                        "-r", "linux-x64", "-c", "Release", "--artifacts-path", root,
                        "-o", root / "dist"], check=True)
        assets = json.loads((root / "obj/Selector/project.assets.json").read_bytes())
        framework, = assets["project"]["frameworks"].values()
        pack, = (d for d in framework["downloadDependencies"]
                 if d["name"] == "Microsoft.NETCore.App.Runtime.NativeAOT.linux-x64")
        relative = Path(pack["name"].lower()) / pack["version"].split(",")[0].lstrip("[")
        runtime = next(Path(p) / relative for p in assets["packageFolders"]
                       if (Path(p) / relative).is_dir())
        return {"selector": (root / "dist/Selector").read_bytes(),
                "dotnet/LICENSE.txt": (runtime / "LICENSE.TXT").read_bytes(),
                "dotnet/NOTICES.txt": (runtime / "THIRD-PARTY-NOTICES.TXT").read_bytes()}


def valid(name):
    return all(re.fullmatch(r"[a-zA-Z0-9_+@.-]+", p) and p not in (".", "..")
               for p in name.split("/"))


def solid(archive, member, names, files, index, executables):
    # Similar objects share a dictionary. BCJ makes relative x86 calls more
    # compressible. STORE the stream so reading it requires no second inflater.
    filters = [{"id": lzma.FILTER_X86},
               {"id": lzma.FILTER_LZMA2, "preset": 9 | lzma.PRESET_EXTREME}]
    with archive.open(zipfile.ZipInfo(member), "w") as raw, lzma.open(
            raw, "wb", filters=filters) as stream:
        for name in names:
            data = files[name].read_bytes()
            index[name] = [len(data), hashlib.sha256(data).hexdigest(), name in executables]
            stream.write(data)


def build(output, product, version, description, files, executables, check, *, preview=False, prerelease=False, scene=None,
          runtime_usr=None, target=None, previous_preview=None, compact_libs=None, private_libraries=None, seal=None):
    if not re.fullmatch(r"[A-Za-z]+", product) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("Expected a product name and three-part version")
    if not {"launch", "icon.png", *executables, check[0]} <= files.keys():
        raise ValueError("Incomplete application")
    index = {}
    output.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as folder:
        tmp = Path(folder) / "setup"
        bootstrap_files = []
        if runtime_usr:
            import portable
            files, executables = dict(files), set(executables)
            bootstrap_files = portable.runtime(runtime_usr, product, files, executables, Path(folder).resolve(), compact_libs, private_libraries)
            if seal:
                seal(files, executables, Path(folder).resolve())
            portable.bootstrap(tmp, target or Path(folder).resolve() / "cargo")
        else:
            subprocess.run(["cc", "-Os", "-s", "-fPIE", "-pie", "-Wl,-z,relro,-z,now",
                            "-Wall", "-Wextra", "-Werror", HERE / "bootstrap.c", "-o", tmp],
                           check=True)
        with zipfile.ZipFile(tmp, "a", zipfile.ZIP_DEFLATED) as archive:
            for name in ("__main__.py", "wizard.py", "evergreen.py"):
                archive.write(HERE / name, name)
            for name, data in selector().items():
                archive.writestr(name, data)
            if scene:
                archive.write(scene[0], "scene.py")
                archive.write(scene[1], "landscape")
                if runtime_usr and scene[1].suffix.lower() == ".jpg":
                    # Keep the original Windows input. Cache its decoded pixels
                    # without a dependency on the user's desktop image loaders.
                    import gi
                    gi.require_version("GdkPixbuf", "2.0")
                    from gi.repository import GdkPixbuf
                    picture = GdkPixbuf.Pixbuf.new_from_file(str(scene[1]))
                    archive.writestr("painting.png", picture.save_to_bufferv("png", [], [])[1])
            for name, source in sorted(files.items()):
                if not valid(name) or source.is_symlink() or not source.is_file():
                    raise ValueError(f"Invalid input {name} from {source}")
                if not bootstrap_files or name == "icon.png":
                    data = source.read_bytes()
                    index[name] = [len(data), hashlib.sha256(data).hexdigest(), name in executables]
                    archive.writestr("app/" + name, data)
            if bootstrap_files:
                wizard = ["runtime/" + path for path in bootstrap_files]
                solid(archive, "runtime.xz", wizard, files, index, executables)
                solid(archive, "payload.xz", sorted(files.keys() - index.keys()), files, index, executables)
                archive.writestr("runtime.lst", "".join(
                    f"{index[name][1]} {index[name][0]} {name.removeprefix('runtime/')}\n"
                    for name in wizard), compress_type=zipfile.ZIP_STORED)
            archive.writestr("setup.json", json.dumps(dict(
                product=product, version=version, description=description, preview=preview,
                files=index, check=check, previous_preview=previous_preview, portable=bool(bootstrap_files), prerelease=prerelease, target="linux-x64"), sort_keys=True))
        tmp.chmod(0o755)
        output.hardlink_to(tmp)

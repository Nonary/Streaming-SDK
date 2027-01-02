"""Run the desktop application with a private /usr, leaving host files untouched."""
import json
import os
from pathlib import Path
import sys


def vulkan_icds(directory):
    # The loader resolves absolute library_path entries without consulting
    # LD_LIBRARY_PATH. Keep vendor manifests and driver selection intact,
    # changing only paths hidden by the private /usr in this mount namespace.
    for path in sorted(directory.glob("*.json")):
        if path.is_symlink() or not path.is_file():
            continue
        try:
            data = json.loads(path.read_bytes())
            library = Path(data["ICD"]["library_path"])
            relative = library.relative_to("/usr")
            if ".." in relative.parts or not library.is_file():
                continue
        except (OSError, ValueError, TypeError, KeyError):
            # Leave malformed or non-absolute entries to the Vulkan loader.
            continue
        data["ICD"]["library_path"] = str(Path("/host-usr") / relative)
        yield path, json.dumps(data).encode()


app = Path(__file__).resolve().parent
usr = app / "runtime"
lib = usr / "lib"
args = [lib / "ld-linux-x86-64.so.2", "--inhibit-cache", "--library-path", lib,
        usr / "bin/bwrap"]
# A distribution runtime, not a permissions boundary. Preserve desktop access
# including the user's device nodes, sockets, files, mount points and network.
for path in sorted(Path("/").iterdir()):
    if path.name in ("usr", "sbin", "bin", "lib", "lib64", "etc", "host-usr", "host-etc"):
        continue
    if path.is_symlink():
        args.extend(["--symlink", os.readlink(path), path])
    elif path.is_dir() and os.access(path, os.X_OK):
        mode = "--dev-bind" if path.name == "dev" else "--bind"
        args.extend([mode, path, path])
args.extend(["--ro-bind", "/usr", "/host-usr", "--ro-bind", usr, "/usr",
             "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib", "/lib64",
             "--symlink", "usr/bin", "/bin", "--symlink", "usr/bin", "/sbin"])
if Path("/etc/ld.so.cache").is_file() and not Path("/etc/ld.so.cache").is_symlink():
    args.extend(["--ro-bind", "/etc", "/etc"])
else:
    args.extend(["--ro-bind", "/etc", "/host-etc", "--dir", "/etc"])
    for path in Path("/etc").iterdir():
        if path.name != "ld.so.cache":
            args.extend(["--symlink", "/host-etc/" + path.name, path])
args.extend(["--ro-bind", usr / "ld.so.cache", "/etc/ld.so.cache"])
for name in ("LD_PRELOAD", "QT_PLUGIN_PATH", "QML2_IMPORT_PATH", "QML_IMPORT_PATH",
             "QT_QPA_PLATFORMTHEME", "GTK_PATH", "GTK_MODULES", "GI_TYPELIB_PATH",
             "GSETTINGS_SCHEMA_DIR", "GDK_PIXBUF_MODULE_FILE", "GST_PLUGIN_PATH_1_0",
             "GIO_MODULE_DIR", "GSETTINGS_BACKEND", "LOCPATH", "GST_PLUGIN_PATH",
             "PYTHONHOME", "PYTHONPATH"):
    args.extend(["--unsetenv", name])
drivers = ["/host-usr/lib/x86_64-linux-gnu", "/host-usr/lib64", "/host-usr/lib",
           "/run/opengl-driver/lib"]
# Vendor dispatchers use both data directories and compiled-in paths.
for name in ("glvnd", "egl", "vulkan", "libdrm", "drirc.d"):
    path = Path("/usr/share") / name
    if path.is_dir():
        args.extend(["--ro-bind", path, path])
# Bubblewrap consumes these descriptors before starting the application.
# Overlay existing files rather than creating links in the read-only runtime.
for path, content in vulkan_icds(Path("/usr/share/vulkan/icd.d")):
    fd = os.memfd_create("vulkan-icd", flags=0)
    with os.fdopen(fd, "wb", closefd=False) as out:
        out.write(content)
        out.seek(0)
    args.extend(["--ro-bind-data", str(fd), path])
extra = [p for p in os.environ.get("PATH", "").split(":") if p.startswith("/") and
         p.split("/")[1] not in ("bin", "usr", "sbin")]
env = {
    "PATH": ":".join([*extra, "/usr/bin", "/host-usr/bin"]),
    "LD_LIBRARY_PATH": ":".join(["/usr/lib", "/usr/lib/libproxy", *drivers]),
    "GBM_BACKENDS_PATH": ":".join(p + "/gbm" for p in drivers),
    "LIBGL_DRIVERS_PATH": ":".join(p + "/dri" for p in drivers),
    "LIBVA_DRIVERS_PATH": ":".join(p + "/dri" for p in drivers),
    "XDG_DATA_DIRS": "/usr/share:/host-usr/local/share:/host-usr/share",
    "FONTCONFIG_FILE": "/usr/share/fonts.conf",
    "XKB_CONFIG_ROOT": "/usr/share/xkeyboard-config-2",
    "QT_QUICK_CONTROLS_STYLE": "Basic",
    "GST_PLUGIN_SYSTEM_PATH_1_0": "/usr/lib/gstreamer-1.0",
    "GST_REGISTRY_1_0": str(Path(os.getenv("XDG_CACHE_HOME") or Path.home() / ".cache")
                            / "nonary/gstreamer-1.0.bin"),
}
if not (usr / "share/xkeyboard-config-2").exists():
    env.pop("XKB_CONFIG_ROOT")
for key, value in env.items():
    args.extend(["--setenv", key, value])
args.extend(["--chdir", app, "--", app / "desktop", *sys.argv[1:]])
os.execv(args[0], args)

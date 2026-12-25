# Executed by the launcher after switching to the worker account. All helpers
# inspect installed driver data, never execute a plugin or its dependencies.
import json
import os
from pathlib import Path
import re
import stat
import subprocess


def emit_encoder_warning(reason, outcome="The worker can try another installed backend."):
    record = dict(operation="encoder.provision", action="Degrade", audit_id=None,
                  warning="Could not provision the selected hardware encoder",
                  reason=" ".join(reason.split())[:200], outcome=outcome)
    os.write(2, json.dumps(record, ensure_ascii=True).encode() + b"\n")


LIB_DIRS = tuple(map(Path, ("/lib", "/lib64", "/usr/lib", "/usr/lib64")))


def installed_libraries(roots, cache):
    # Mount individual ELF objects under the names the loader will look up.
    # readelf reads metadata only; ldd may execute an ELF interpreter.
    allowed = [base.resolve() for base in LIB_DIRS]
    mounts = {}
    pending = list(roots)
    while pending:
        name = pending.pop()
        path = Path(name) if os.path.isabs(name) else cache.get(name)
        if path is None:
            raise ValueError(f"Missing installed encoder library {name}")
        if path in mounts:
            continue
        source = path.resolve(strict=True)
        if (".." in path.parts or not any(source.is_relative_to(base) for base in allowed)
                or not any(path.is_relative_to(base) for base in LIB_DIRS)
                or not re.fullmatch(r"[A-Za-z0-9_.+-]+\.so(?:\.[A-Za-z0-9_.+-]+)?", path.name)
                or not source.is_file()):
            raise ValueError("Encoder libraries must be installed shared objects in system library directories")
        dynamic = subprocess.check_output(["/usr/bin/readelf", "-dW", source], stderr=subprocess.DEVNULL, text=True)
        mounts[path] = source
        pending.extend(re.findall(r"\(NEEDED\).*?\[(.*?)\]", dynamic))
    return mounts


def library_cache():
    cache = {}
    listing = subprocess.check_output(["/sbin/ldconfig", "-p"], text=True)
    for name, path in re.findall(r"^\s*(\S+)\s+\([^\n]*?\) => (\S+)$", listing, re.M):
        # lib64 and native multiarch precede their compatibility ABI in the cache.
        path = Path(path)
        if any(path.is_relative_to(base) for base in LIB_DIRS):
            cache.setdefault(name, path)
    return cache


def device_runtime(node, cache):

    if not re.fullmatch(r"/dev/dri/renderD[0-9]+", str(node)):
        raise ValueError("Select a DRM render node under /dev/dri")
    info = node.lstat()
    minor = os.minor(info.st_rdev)
    if (not stat.S_ISCHR(info.st_mode) or os.major(info.st_rdev) != 226
            or minor != int(node.name[7:]) or minor < 128):
        raise ValueError("Selected device is not a DRM render node")
    # Check the actual worker account's ACL before handing Bubblewrap a device.
    with node.open("r+b", buffering=0):
        pass
    drm = (Path("/sys/class/drm") / node.name).resolve(strict=True)
    device = (drm / "device").resolve(strict=True)
    vendor = (device / "vendor").read_text().strip()
    args = ["--dev-bind", str(node), str(node), "--proc", "/proc",
            "--tmpfs", "/proc/driver", "--size", "67108864", "--tmpfs", "/tmp",
            "--setenv", "VIBESHINE_RENDER_NODE", str(node)]
    for name in ("null", "zero", "urandom"):
        args += ["--dev-bind", "/dev/" + name, "/dev/" + name]

    # libdrm resolves the selected character device back to its bus identity.
    for alias, target in [(Path("/sys/dev/char") / f"226:{minor}", drm),
                          (Path("/sys/class/drm") / node.name, drm),
                          (drm / "device", device),
                          (Path("/sys/bus/pci/devices") / device.name, device)]:
        args += ["--symlink", str(target), str(alias)]
    for directory in (drm, device):
        for attribute in ("subsystem", "driver"):
            link = directory / attribute
            if link.is_symlink():
                target = link.resolve(strict=True)
                args += ["--dir", str(target), "--symlink", str(target), str(link)]
        for attribute in ("dev", "uevent", "vendor", "device", "revision", "subsystem_vendor", "subsystem_device"):
            path = directory / attribute
            if path.is_file() and not path.is_symlink():
                args += ["--ro-bind", str(path), str(path)]

    roots = []
    extra_mounts = {}
    if vendor == "0x10de" and (device / "driver").resolve().name == "nvidia":
        # Map this DRM device to the same PCI GPU in the proprietary driver.
        information = Path("/proc/driver/nvidia/gpus") / device.name / "information"
        fields = dict(line.split(":", 1) for line in information.read_text().splitlines() if ":" in line)
        if "Device Minor" not in fields or "GPU UUID" not in fields:
            raise ValueError("The NVIDIA driver did not identify the selected PCI device")
        gpu_minor = int(fields["Device Minor"].strip())
        for name in (f"nvidia{gpu_minor}", "nvidiactl", "nvidia-uvm"):
            path = Path("/dev") / name
            if not stat.S_ISCHR(path.lstat().st_mode):
                raise ValueError(f"Expected a character device at {path}")
            args += ["--dev-bind", str(path), str(path)]
        for path in (information, Path("/proc/driver/nvidia/params"), Path("/proc/driver/nvidia/version")):
            args += ["--ro-bind", str(path), str(path)]
        args += ["--setenv", "CUDA_VISIBLE_DEVICES", fields["GPU UUID"].strip(),
                 "--size", "67108864", "--tmpfs", "/dev/shm"]
        for name in ("libnvidia-gpucomp.so", "libnvidia-ptxjitcompiler.so.1", "libnvidia-nvvm.so.4"):
            if name in cache:
                roots.append(name)
        roots.extend(["libcuda.so.1", "libnvidia-encode.so.1"])
        # The native DMA-BUF importer loads GLVND and the NVIDIA GBM platform
        # on the selected render node. A CUDA-only installation still encodes CPU input.
        egl = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json"
        if Path(egl).is_file() and "libEGL_nvidia.so.0" in cache:
            names = ("libEGL.so.1", "libGL.so.1", "libEGL_nvidia.so.0")
            try:
                extra_mounts = installed_libraries(names, cache)
            except (OSError, ValueError, subprocess.SubprocessError) as error:
                emit_encoder_warning(str(error), "NVIDIA DMA-BUF import is unavailable. CUDA can still encode CPU frames.")
            else:
                args += ["--ro-bind", egl, egl]
    else:
        roots.extend(["libva.so.2", "libva-drm.so.2"])
        va = cache.get("libva.so.2")
        if va is None:
            raise ValueError("Missing installed encoder library libva.so.2")
        drivers = va.parent / "dri"
        names = {"0x8086": ["iHD", "i965"], "0x1002": ["radeonsi", "r600"], "0x10de": ["nouveau"]}.get(vendor, [])
        selected = [str(drivers / (name + "_drv_video.so")) for name in names
                    if (drivers / (name + "_drv_video.so")).is_file()]
        roots.extend(selected)
        args += ["--setenv", "LIBVA_DRIVERS_PATH", str(drivers)]

    args += ["--remount-ro", "/proc/driver", "--remount-ro", "/proc"]
    return args, roots, extra_mounts


def encoder_mounts(config):
    cache = library_cache()
    # Keep the plugin's declared libraries available for its software fallback
    # even if hardware is missing or a driver dependency cannot be resolved.
    mounts = installed_libraries(config["libraries"], cache)
    args = []
    if config["render_node"]:
        try:
            args, drivers, extra_mounts = device_runtime(Path(config["render_node"]), cache)
            mounts.update(installed_libraries(drivers, cache))
            mounts.update(extra_mounts)
        except (OSError, ValueError, subprocess.SubprocessError) as error:
            emit_encoder_warning(str(error))
            args = []
    for path, source in mounts.items():
        args += ["--ro-bind", str(source), str(path)]
        if source.name != path.name and source not in mounts:
            args += ["--ro-bind", str(source), str(source)]
    if mounts:
        args += ["--setenv", "LD_LIBRARY_PATH", ":".join(sorted({str(p.parent) for p in mounts}))]
    return args

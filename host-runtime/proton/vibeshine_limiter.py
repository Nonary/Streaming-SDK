"""Read a lease for this Steam app from the running streaming host."""
import atexit
import json
import os
from pathlib import Path
import shutil
import socket
import struct
import sys
import tempfile
import time

_SHIM = "/usr/$LIB/mangohud/libMangoHud_shim.so"
_MAX_STATE = 4096


def read_message(connection, limit, timeout):
    deadline = time.monotonic() + timeout
    message = bytearray()
    while b"\n" not in message:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or len(message) > limit:
            raise ValueError("policy message exceeded its budget")
        connection.settimeout(remaining)
        chunk = connection.recv(min(4096, limit + 1 - len(message)))
        if not chunk:
            raise ValueError("incomplete policy message")
        message.extend(chunk)
    if len(message) > limit or message.count(b"\n") != 1 or message[-1] != 10:
        raise ValueError("invalid policy message")
    return json.loads(message)


def _request_policy(app_id):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(0.2)
        # Abstract sockets are scoped to a network namespace. The private
        # Steam home survives pressure-vessel and belongs to this seat alone.
        if os.environ.get("VIBESHINE_PRIVATE_PROTON") == "1":
            connection.connect(str(Path.home() / ".steam/vibeshine.frame-limiter.v1"))
        else:
            connection.connect("\0vibeshine.frame-limiter.v1." + str(os.getuid()))
        _, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
        if uid != os.getuid():
            raise ValueError("policy peer belongs to another user")
        connection.sendall(json.dumps({"version": 1, "app_id": app_id}).encode() + b"\n")
        reply = read_message(connection, _MAX_STATE, 0.2)
    if not isinstance(reply, dict) or reply.get("version") != 1:
        raise ValueError("invalid policy reply")
    policy = reply.get("policy")
    if policy is not None and not isinstance(policy, dict):
        raise ValueError("invalid policy")
    return policy


def _color_edits(policy, inherited):
    # Older Core versions send a limiter alone. Absence is not evidence of SDR.
    if "color_mode" not in policy and "wayland_hdr_compatibility" not in policy:
        return {}
    mode = policy.get("color_mode")
    wayland = policy.get("wayland_hdr_compatibility")
    if mode not in ("hdr", "sdr", "sdr10") or type(wayland) is not bool or (wayland and mode != "hdr"):
        raise ValueError("invalid launch color policy")
    hdr = "1" if mode == "hdr" else "0"
    defaults = {"PROTON_ENABLE_HDR": hdr, "DXVK_HDR": hdr}
    if wayland:
        defaults.update(ENABLE_HDR_WSI="1", PROTON_ENABLE_WAYLAND="1")
    return {key: value for key, value in defaults.items() if not inherited.get(key)}


def _edits(policy, inherited):
    colors = _color_edits(policy, inherited)
    if policy.get("provider") == "none" and "color_mode" in policy:
        return colors
    return {**_limiter_edits(policy, inherited), **colors}


def _limiter_edits(policy, inherited):
    provider = policy.get("provider")
    rate = policy.get("limit_millihz")
    preset = policy.get("preset")
    method = policy.get("method")
    graph = policy.get("graph")
    if (provider not in ("proton", "mangohud-proton", "mangohud")
            or type(rate) is not int or not 1 <= rate <= 1_000_000
            or preset not in ("custom", "1", "2", "3", "4")
            or method not in ("early", "late") or type(graph) is not bool):
        raise ValueError("invalid limiter policy")
    rate_text = f"{rate // 1000}.{rate % 1000:03d}".rstrip("0").rstrip(".")
    overlay = provider != "proton"
    changes = {}
    if provider != "mangohud":
        dxvk_rate = str(max(1, (rate + 500) // 1000))
        current = inherited.get("DXVK_CONFIG", "")
        clauses = [f"{key} = {dxvk_rate}" for key in
                   ("dxvk.maxFrameRate", "dxgi.maxFrameRate", "d3d9.maxFrameRate")]
        changes["DXVK_CONFIG"] = "; ".join(([current] if current else []) + clauses)
        changes["DXVK_FRAME_RATE"] = dxvk_rate
        changes["VKD3D_FRAME_RATE"] = rate_text
    if overlay:
        config = ["read_cfg"]
        if inherited.get("MANGOHUD_CONFIG"):
            config.append(inherited["MANGOHUD_CONFIG"])
        if preset != "custom":
            config.append(f"preset={preset}")
        if policy.get("automatic") is True or provider == "mangohud-proton" or preset != "custom" or graph:
            config.append("no_display=0")
        if graph:
            config.append("frame_timing=1")
        config.extend((f"fps_limit_method={method}",
                       f"fps_limit={rate_text if provider == 'mangohud' else '0'}"))
        changes["MANGOHUD"] = "1"
        changes["MANGOHUD_CONFIG"] = ",".join(config)
    else:
        changes["MANGOHUD"] = None
        changes["MANGOHUD_CONFIG"] = None
    changes["MANGOHUD_FPS_LIMIT"] = (
        rate_text if provider == "mangohud" and rate % 1000 == 0 else None
    )
    preload = [item for item in inherited.get("LD_PRELOAD", "").split(":")
               if item and item != _SHIM]
    if overlay:
        preload.append(_SHIM)
    changes["LD_PRELOAD"] = ":".join(preload) or None
    return changes


def _container_overlay(changes, inherited, host_root=Path("/run/host"), temporary_parent=None):
    """Expose installed host overlay libraries inside pressure-vessel only.

    Keep other Vulkan layers and preloads intact. The private manifests and
    symlinks live for the Proton process, which waits for its game to exit.
    """
    source_directory = host_root / "usr/share/vulkan/implicit_layer.d"
    if changes.get("MANGOHUD") != "1" or not source_directory.is_dir():
        return changes
    manifests = []
    for source in sorted(source_directory.glob("MangoHud*.json"))[:8]:
        data = source.read_bytes()
        if len(data) > 65536:
            raise ValueError("overlay manifest too large")
        document = json.loads(data)
        layer = document.get("layer", {})
        library = layer.get("library_path")
        if not isinstance(library, str) or not Path(library).is_absolute():
            continue
        mapped = host_root / library.lstrip("/")
        if not mapped.is_file():
            continue
        layer["library_path"] = str(mapped)
        manifests.append((source.name, document))
    if not manifests:
        return changes
    directory = Path(tempfile.mkdtemp(prefix="streaming-mangohud-", dir=temporary_parent))
    try:
        layers = directory / "implicit_layer.d"
        layers.mkdir(mode=0o700)
        for name, document in manifests:
            (layers / name).write_text(json.dumps(document), encoding="utf-8")
        # $LIB names are distribution-specific (and can be identical for both
        # ELF classes). $PLATFORM lets each game's loader select its own class.
        for bits, candidates, layouts in [
            (2, ("usr/lib/mangohud", "usr/lib64/mangohud", "usr/lib/x86_64-linux-gnu/mangohud"),
             ("x86_64", "haswell", "xeon_phi")),
            (1, ("usr/lib32/mangohud", "usr/lib/i386-linux-gnu/mangohud"),
             ("i686", "i586", "i486", "i386")),
        ]:
            for relative in candidates:
                source = host_root / relative
                shim = source / "libMangoHud_shim.so"
                if not shim.is_file():
                    continue
                with shim.open("rb") as handle:
                    if handle.read(5) != b"\x7fELF" + bytes([bits]):
                        continue
                for layout in layouts:
                    target = directory / "platform" / layout
                    target.mkdir(mode=0o700, parents=True, exist_ok=True)
                    for library in ("libMangoHud_shim.so", "libMangoHud_opengl.so"):
                        if (source / library).is_file():
                            (target / library).symlink_to(source / library)
                break
        preloads = [item for item in changes.get("LD_PRELOAD", "").split(":") if item and item != _SHIM]
        preloads.append(str(directory / "platform/$PLATFORM/libMangoHud_shim.so"))
        changes["LD_PRELOAD"] = ":".join(preloads)
        key = "VK_IMPLICIT_LAYER_PATH" if inherited.get("VK_IMPLICIT_LAYER_PATH") else "VK_ADD_IMPLICIT_LAYER_PATH"
        changes[key] = str(layers) + (":" + inherited[key] if inherited.get(key) else "")
        atexit.register(shutil.rmtree, directory, ignore_errors=True)
        return changes
    except BaseException:
        shutil.rmtree(directory, ignore_errors=True)
        raise


def apply(namespace):
    try:
        settings = namespace.setdefault("user_settings", {})
        session = namespace.get("g_session") or getattr(sys.modules.get("__main__"), "g_session", None)
        environment = getattr(session, "env", None)
        if not isinstance(settings, dict) or not isinstance(environment, dict):
            return False
        app_id = environment.get("SteamAppId") or environment.get("SteamGameId")
        if not isinstance(app_id, str) or not app_id.isascii() or not app_id.isdigit() or len(app_id) > 10:
            return False
        policy = _request_policy(app_id)
        if policy is None:
            return False
        inherited = dict(settings)
        inherited.update(environment)
        changes = _edits(policy, inherited)
        automatic = policy.get("automatic") is True and policy.get("provider") == "mangohud"
        try:
            changes = _container_overlay(changes, inherited)
            if automatic and Path("/run/host/usr").is_dir() and not any(
                    key in changes for key in ("VK_ADD_IMPLICIT_LAYER_PATH", "VK_IMPLICIT_LAYER_PATH")):
                changes = _edits(dict(policy, provider="proton"), inherited)
        except (OSError, ValueError, TypeError, KeyError, IndexError, RecursionError):
            # A broken optional MangoHUD manifest must not lose HDR defaults.
            changes = (_edits(dict(policy, provider="proton"), inherited)
                       if automatic else _color_edits(policy, inherited))
            if not changes:
                return False
        for key, value in changes.items():
            for mapping in (settings, environment):
                if value is None:
                    mapping.pop(key, None)
                else:
                    mapping[key] = value
        return True
    except (OSError, ValueError, TypeError, KeyError, IndexError, RecursionError):
        return False

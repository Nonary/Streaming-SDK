#!/usr/bin/env python3
"""Exercise a viewer that uses the SDK only to manage plugins."""
import argparse
from copy import copy
from contextlib import ExitStack, contextmanager
from threading import Timer
import json
import os
from pathlib import Path
import shlex
import shutil
import socket
import stat
import subprocess as sp
import sys
import tempfile

HERE = Path(__file__).resolve().parent
MAC = sys.platform == "darwin"
WIN = os.name == "nt"
EXT = ".dll" if WIN else ".dylib" if MAC else ".so"
CC = [os.environ.get("CC", "gcc" if WIN else "cc"), "-std=c11", "-O2",
      "-Wall", "-Wextra", "-Werror"]
SHARED = ["-shared"] if WIN else ["-fPIC", "-dynamiclib" if MAC else "-shared"]
FFMPEG = ["ffmpeg", "-nostdin", "-v", "error"]
Y = 1280 * 720
FRAME = Y * 3 // 2
LEVELS = "core.video-filter.levels"
WARM = "core.video-draw.warm"
MARKER = "core.video-filter.marker"
SIGNED = "tsuki.shadow-lift"


def check(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def clip(sdk):
    """Unpack the SDK's test recording into Annex B access units."""
    source = (sdk / "runtime/assets/sweep-720p.h264au").read_bytes()
    packet = bytearray()
    while source:
        n = int.from_bytes(source[:4], "big")
        check(0 < n <= len(source) - 4, "truncated H.264 fixture")
        packet += source[4:4+n]
        source = source[4+n:]
    return packet


def decoder(source):
    return [*FFMPEG, "-f", "h264", "-r", "240", "-i", source,
            "-fps_mode", "passthrough", "-pix_fmt", "yuv420p", "-f", "rawvideo", "pipe:1"]


def stream(command, env, packet):
    """A local TCP source feeds the application's FFmpeg decoder and viewer."""
    with socket.create_server(("127.0.0.1", 0)) as listener:
        listener.settimeout(15)
        url = f"tcp://127.0.0.1:{listener.getsockname()[1]}"
        with sp.Popen(decoder(url), stdout=sp.PIPE) as codec:
            try:
                with listener.accept()[0] as peer:
                    peer.settimeout(15)
                    peer.sendall(packet)
                images = sp.check_output(command, env=env, stdin=codec.stdout, timeout=90)
                check(codec.wait(timeout=15) == 0, "decoder failed")
                return images
            finally:
                if codec.poll() is None:
                    codec.kill()


def draw_flags(mode, env, module):
    sources = [module / "plugin_draw.c"]
    if WIN:
        return [], sources + [HERE / "draw_win.c"], ["-ld3d11", "-ld3dcompiler"]

    targets = ["sdl2"] if MAC else ["sdl2", "glesv2" if mode == "gles" else "gl"]

    def pkg(option):
        return shlex.split(sp.check_output(["pkg-config", option, *targets], text=True))

    flags = pkg("--cflags")
    libs = pkg("--libs") + (["-framework", "OpenGL"] if MAC else []) + ["-lm"]
    env["SDL_RENDER_DRIVER"] = "opengles2" if mode == "gles" else "opengl"
    if not MAC:
        env.update(SDL_VIDEODRIVER="offscreen", LIBGL_ALWAYS_SOFTWARE="1")
    if mode == "gles":
        flags.append("-DSTREAMING_GLES")
    elif mode == "gl21" and not MAC:
        flags.append("-DSTREAMING_GL21")
        env["MESA_GL_VERSION_OVERRIDE"] = "2.1"
    return flags, sources + [module / "draw_gl.c", HERE / "draw.c"], libs


class Example:
    """Build and run the external viewer against one SDK installation."""

    def __init__(self, args, work, cleanup):
        self.sdk = args.sdk.resolve(strict=True)
        self.examples = self.sdk / "client/examples"
        self.work = work
        self.cleanup = cleanup
        self.cc = [*CC, "-I", self.sdk / "client/include"]
        library = args.library.resolve(strict=True)
        # On ELF targets, record the library name instead of an absolute
        # build path in the viewer, even when the SDK has no SONAME.
        self.link = [library] if WIN or MAC else ["-L", library.parent, "-l:" + library.name]
        self.env = os.environ.copy()
        for name in ("STREAMING_MODULES", "STREAMING_MODULAR_CLIENT"):
            self.env.pop(name, None)
        if WIN:
            self.env["PATH"] = str(library.parent) + os.pathsep + self.env["PATH"]
        else:
            self.link += ["-Xlinker", "-rpath", "-Xlinker", library.parent]
        if args.android_runner:
            self.env["ANDROID_GUEST_LIBS"] = str(library.parent)
        self.data, self.empty = work / "private data", work / "empty package"
        self.data.mkdir(0o700)
        self.empty.mkdir(0o700)
        self.seal(self.empty)
        app = work / ("viewer.exe" if WIN else "viewer")
        sp.check_call([*self.cc, HERE / "viewer.c", *self.link, "-o", app])
        self.viewer = ([args.android_runner] if args.android_runner else []) + [app]

    def seal(self, path):
        # Keep bundled native code and bindings read-only on Unix.
        if WIN:
            return
        for item in [*path.iterdir(), path]:
            self.cleanup.callback(item.chmod, stat.S_IMODE(item.stat().st_mode))
            item.chmod(0o400 if item.suffix == ".json" else 0o500)

    def run(self, package, *args, pixels=b"", status=0, profile=None):
        command = [*self.viewer, profile or self.data, package, *args]
        result = sp.run(command, input=pixels, env=self.env, timeout=90, capture_output=True)
        check(result.returncode == status,
              f"{package.name} {args} returned {result.returncode} (expected {status}): {result.stderr!r}")
        return result

    @contextmanager
    def running(self, package, frame, expected):
        """Keep the original session open while a different process edits its profile."""
        with sp.Popen([*self.viewer, self.data, package], env=self.env,
                      stdin=sp.PIPE, stdout=sp.PIPE) as app:
            timeout = Timer(90, app.kill)
            timeout.start()
            try:
                def send():
                    app.stdin.write(frame)
                    app.stdin.flush()
                    check(app.stdout.read(FRAME) == expected, "open session changed unexpectedly")

                send()
                yield
                send()
                app.stdin.close()
                check(app.wait(timeout=10) == 0, "viewer did not close cleanly")
            finally:
                timeout.cancel()
                if app.poll() is None:
                    app.kill()

    def manage(self, package, *args):
        result = self.run(package, *args)
        check(not any(name in result.stderr for name in (b"marker bind", b"viewer bind", b"decorator bind")),
              "management invoked a provider entry point")
        reply = json.loads(result.stdout)
        check(reply["ok"], reply)
        return reply["state"]


def drawing(test, mode, raw):
    # Preconvert once for legacy GL as well as D3D. Independent macOS SDL
    # YUV conversions can differ by one code even with the effect disabled.
    if WIN or mode == "gl21":
        raw = sp.check_output([*FFMPEG, "-f", "rawvideo", "-video_size", "1280x720",
                               "-pix_fmt", "yuv420p", "-i", "pipe:0", "-vf", "scale=160:90",
                               "-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"], input=raw, timeout=90)
    flags, sources, libs = draw_flags(mode, test.env, test.sdk / "modules/client")
    if mode == "gl21":
        flags.append("-DDRAW_RGBA_INPUT")
    app = test.work / ("draw.exe" if WIN else "draw")
    sp.check_call([*test.cc, *flags, "-DWITH_DRAW", HERE / "viewer.c", *sources, *test.link, *libs, "-o", app])
    warm = test.work / "draw package"
    warm.mkdir(0o700)
    sp.check_call([*test.cc, *flags, *SHARED, test.examples / "draw/warm.c", *libs, "-o", warm / (WARM + EXT)])
    shutil.copyfile(test.examples / "draw/video-draw.warm.json", warm / "video-draw.warm.json")
    test.seal(warm)

    def render(package, mode="--draw"):
        return sp.check_output([app, test.data, package, mode], input=raw, timeout=90, env=test.env)

    before = render(test.empty)
    after = render(warm)
    if WIN:
        check(before == raw, "D3D11 baseline changed a byte")
    elif mode == "gl21":
        # glReadPixels returns rows from the bottom up.
        stride = 160 * 4
        rows = [raw[i:i + stride] for i in range(0, len(raw), stride)]
        flipped = b"".join(row for i in range(0, len(rows), 90) for row in reversed(rows[i:i + 90]))
        check(before == flipped, "GL21 baseline changed a byte")
    check(len(before) == len(after) == 60 * 160 * 90 * 4, "expected 60 RGBA pictures")
    for channel in (0, 1, 3):
        a, b = before[channel::4], after[channel::4]
        if a != b:
            index = next(i for i, (x, y) in enumerate(zip(a, b)) if x != y)
            raise RuntimeError(f"unexpected {'RGBA'[channel]} change at pixel {index}: "
                               f"{a[index]} to {b[index]}, largest delta "
                               f"{max(abs(x - y) for x, y in zip(a, b))}")
    check(before != after, "missing colour effect")
    check(all(abs(old - 2 * new) <= 1 for old, new in zip(before[2::4], after[2::4])),
          "wrong blue channel")
    # The same viewport supplied by the viewer or the packaged Zoom
    # provider must compose identically with a separately packaged effect.
    both = test.work / "draw with zoom"
    both.mkdir(0o700)
    for file in warm.iterdir():
        shutil.copyfile(file, both / file.name)
    sp.check_call([*test.cc, *flags, *SHARED, test.examples / "draw/zoom.c", *libs,
                   "-o", both / ("core.video-draw.zoom" + EXT)])
    shutil.copyfile(test.examples / "draw/video-draw.zoom.json", both / "video-draw.zoom.json")
    test.seal(both)
    cropped = render(warm, "--draw-view")
    zoom = render(both)
    check(len(cropped) == len(zoom) == len(after) and cropped != after and zoom != after,
          "missing zoom frames or unchanged viewport")
    # draw.c checks exact geometry. Legacy macOS GL may round bilinear
    # interpolation by one RGB code, as in the native plugin_draw pixel test.
    if MAC and mode == "gl21":
        delta = max(abs(x - y) for x, y in zip(cropped, zoom))
        check(cropped[3::4] == zoom[3::4] and delta <= 1,
              f"linked viewport differs from packaged Zoom by up to {delta}")
    else:
        check(cropped == zoom, "linked viewport differs from packaged Zoom")
    print(f"PASS linked video-draw/1 ({mode}) with a packaged effect and matching packaged Zoom.")

    page, = test.manage(warm, "state")["settings"]["pages"]
    test.manage(warm, "save-settings", WARM, page["revision"], '{"enabled":false}')
    check(render(warm) == before, "disabled draw changed the image")
    print(f"PASS video-draw/1 ({mode}), 60 frames, {len(before)//4:,} pixels. "
          "Only blue halved. Disabling restores the original image.")


def adjust(pixels, delta):
    table = bytes(max(0, min(n + delta, 255)) for n in range(256))
    return pixels[:Y].translate(table) + pixels[Y:]


def filters(test, raw, packet, offline):
    empty = test.empty
    levels = test.work / "levels"
    levels.mkdir(0o700)

    def levels_page():
        pages = test.manage(levels, "state")["settings"]["pages"]
        return next(p for p in pages if p["id"] == LEVELS)

    check(not test.manage(empty, "state")["providers"], "unexpected provider in empty package")
    check(test.run(empty, pixels=raw).stdout == raw, "pass-through changed a byte")
    sp.check_call([*test.cc, *SHARED, test.examples / "levels.c", "-o", levels / (LEVELS + EXT)])
    shutil.copyfile(test.examples / "video-filter.json", levels / "video-filter.json")
    test.seal(levels)
    provider, = test.manage(levels, "state")["providers"]
    check(provider["id"] == LEVELS and provider["contract"] == "video-filter/1", "provider discovery")
    check(levels_page()["config"]["strength"] == 5, "binding defaults")
    adjusted = (test.run(levels, pixels=raw).stdout if offline else
                stream([*test.viewer, test.data, levels], test.env, packet))
    check(len(adjusted) == len(raw), "wrong output length")
    for pos in range(0, len(raw), FRAME):
        check(adjusted[pos:pos+FRAME] == adjust(raw[pos:pos+FRAME], 13), f"frame {pos // FRAME}")
    print(f"PASS video-filter/1 over {'pipes' if offline else 'loopback TCP'}. "
          f"60 frames, {len(raw):,} bytes per run. Original bypass, +13 luma and unchanged chroma.")

    frame = raw[:FRAME]
    other = test.work / "other data"
    other.mkdir(0o700)
    # Every call is a fresh client process. Edits must persist, remain scoped to
    # the chosen private directory, and reject stale revisions and bad values.
    revision = levels_page()["revision"]
    test.run(levels, "save-settings", LEVELS, revision, '{"strength":26}', status=6)
    with test.running(levels, frame, adjust(frame, 13)):
        test.manage(levels, "save-settings", LEVELS, revision, '{"strength":10,"direction":"Darker"}')
        stale = test.run(levels, "save-settings", LEVELS, revision, "{}", status=6)
        check(b"stale_settings" in stale.stderr, "missing revision error code")
        check(test.run(levels, pixels=frame).stdout == adjust(frame, -26), "saved settings")
    check(test.run(levels, pixels=frame, profile=other).stdout == adjust(frame, 13), "profile isolation")
    test.manage(levels, "save-settings", LEVELS, levels_page()["revision"], '{"enabled":false}')
    check(test.run(levels, pixels=frame).stdout == frame, "disabled filter")
    test.manage(levels, "save-settings", LEVELS, levels_page()["revision"], "{}")
    print("PASS discovery, persistence, isolation, bad/stale edits, disable and reset.")

    return levels


def signed_operations(test, levels, frame):
    empty = test.empty
    # Independent signed operations come from the offline SDK collection.
    installed = test.manage(empty, "install", "streaming:collection", SIGNED)
    check(not installed["installed"][0]["enabled"], "install enabled the operation")
    with test.running(empty, frame, frame):
        test.manage(empty, "enable", SIGNED)
        lifted = test.run(empty, pixels=frame).stdout
        check(lifted != frame and lifted[Y:] == frame[Y:], "signed LUT without a native plugin")
    check(test.run(levels, pixels=frame).stdout == adjust(lifted, 13), "signed before native")
    pages = {p["id"]: p["revision"] for p in test.manage(levels, "state")["settings"]["pages"]}
    for owner, other in [(SIGNED, LEVELS), (LEVELS, SIGNED)]:
        rejected = test.run(levels, "save-settings", owner, pages[other], '{"strength":10}', status=6)
        check(b"stale_settings" in rejected.stderr, "revision accepted for the wrong owner")
    test.manage(levels, "save-settings", SIGNED, pages[SIGNED], '{"strength":0}')
    stale = test.run(levels, "save-settings", SIGNED, pages[SIGNED], "{}", status=6)
    check(b"stale_settings" in stale.stderr, "managed revision reused")
    check(test.run(empty, pixels=frame).stdout == frame, "stale managed edit changed the profile")
    test.manage(empty, "configure", SIGNED, '{"strength":0}')
    check(test.run(empty, pixels=frame).stdout == frame, "managed settings")
    test.manage(empty, "configure", SIGNED, "{}")
    check(test.run(empty, pixels=frame).stdout == lifted, "managed defaults")
    test.manage(empty, "disable", SIGNED)
    check(test.run(empty, pixels=frame).stdout == frame, "disabled managed plugin ran")
    check(not test.manage(empty, "uninstall", SIGNED)["installed"], "managed plugin still installed")
    print("PASS managed install, enable, signed LUT before native, configure, disable and uninstall.")


def providers(test, levels, frame):
    missing, invalid, clash = (test.work / name for name in ("missing", "invalid", "clash"))
    for folder in (missing, invalid, clash):
        folder.mkdir(0o700)
    shutil.copyfile(levels / "video-filter.json", missing / "video-filter.json")
    test.seal(missing)
    check(not test.run(missing, pixels=frame, status=2).stdout, "missing library bypassed")

    marker = json.dumps({"contract": "video-filter/1", "id": MARKER, "name": "Marker"})
    (invalid / "video-filter.json").write_text(marker, encoding="utf-8")
    sp.check_call([*test.cc, *SHARED, "-DBAD_ABI", HERE / "marker.c", "-o", invalid / (MARKER + EXT)])
    test.seal(invalid)
    # This package has a noisy entry point that advertises a bad ABI.
    # Discovering, installing and changing an unrelated signed operation
    # must all succeed without touching that entry point.
    installed = test.manage(invalid, "install", "streaming:collection", SIGNED)
    check(not installed["installed"][0]["enabled"], "unexpected opt-in")
    test.manage(invalid, "uninstall", SIGNED)
    failed = test.run(invalid, pixels=frame, status=2)
    check(not failed.stdout and b"marker bind" in failed.stderr and b"marker open" not in failed.stderr,
          "bad ABI must be rejected before open")
    shutil.copyfile(levels / "video-filter.json", clash / "video-filter.levels.json")
    shutil.copyfile(levels / (LEVELS + EXT), clash / (LEVELS + EXT))
    # Default filters stack. Only an explicit exclusive claim should require a choice.
    exclusive = dict(json.loads(marker), claims={"video-filter": "exclusive"})
    (clash / "video-filter.marker.json").write_text(json.dumps(exclusive), encoding="utf-8")
    sp.check_call([*test.cc, *SHARED, HERE / "marker.c", "-o", clash / (MARKER + EXT)])
    test.seal(clash)
    question, = test.manage(clash, "state")["choices"]
    check(question["claim"] == "video-filter" and question["needed"] and not question["active"],
          "expected unresolved filter choice")
    check(test.run(clash, pixels=frame).stdout == frame, "unresolved filter ran")
    test.manage(clash, "choose", "video-filter", MARKER)
    normal = test.run(clash, pixels=frame)
    short = test.run(clash, pixels=frame[:-1], status=3)
    check(normal.stdout == bytes([frame[0] ^ 128]) + frame[1:] and not short.stdout, "marker")
    for result in (normal, short):
        check(result.stderr.count(b"marker open") == result.stderr.count(b"marker close") == 1,
              "provider lifecycle")
    with test.running(clash, frame, normal.stdout):
        test.manage(clash, "choose", "video-filter", LEVELS)
        switched = test.run(clash, pixels=frame)
        check(switched.stdout == adjust(frame, 13) and b"marker open" not in switched.stderr,
              "wrong provider active")
    print("PASS open sessions retain settings, signed operations and selected providers across edits.")
    print("PASS missing and incompatible providers, conflict resolution, saved choices and cleanup.")


def companion(test, levels, helper, frame):
    # A separate launcher edits the same settings as the application using the C API.
    identity = ["--app-id", "org.example.viewer", "--app-version", "1.0.0",
                "--private-data", test.data, "--bundled-plugins", levels]
    result = sp.check_output([helper, *identity, "plugins", "check-media"], env=test.env, timeout=20)
    check(LEVELS.encode() in result, "preflight missed the native filter")
    client = [sys.executable, test.examples / "providers/settings.py", helper, LEVELS, *identity]
    for edit, offset in [(["--set", "strength=10"], 26), (["--reset"], 13)]:
        sp.check_output([*client, *edit], env=test.env, timeout=30)
        check(test.run(levels, pixels=frame).stdout == adjust(frame, offset), "companion edit")
    print("PASS standalone companion preflight and Python settings shared with the C viewer.")


OWNER = "core.video-filter.viewer"


def linked_viewer(base):
    test = copy(base)
    test.data = test.work / "viewer profile"
    test.data.mkdir(0o700)
    app = test.work / ("linked.exe" if WIN else "linked")
    sp.check_call([*test.cc, "-DWITH_OWNER", HERE / "viewer.c", *test.link, "-o", app])
    test.viewer = [*base.viewer[:-1], app]
    return test


def wrapper(test, name, *flags, requires="^1", levels=None):
    decorator = "core.video-filter.decorator"
    package = test.work / name
    package.mkdir(0o700)
    binding = {"id": decorator, "contract": "video-filter/1", "version": "1.0.0",
               "name": "Decorator", "supports": {OWNER: requires}}
    (package / "video-filter.decorator.json").write_text(json.dumps(binding), encoding="utf-8")
    sp.check_call([*test.cc, *SHARED, *flags, HERE / "decorator.c", "-o", package / (decorator + EXT)])
    if levels:
        for file in ("video-filter.json", LEVELS + EXT):
            shutil.copyfile(levels / file, package / file)
    test.seal(package)
    return package


def linked_owner(base, levels, frame):
    """The same FFmpeg viewer keeps its existing brightness implementation."""
    test = linked_viewer(base)
    owner = OWNER

    def marked(gain):
        data = adjust(frame, gain)
        return bytes([data[0] ^ 128]) + data[1:]

    state = test.manage(test.empty, "state")
    provider, = state["providers"]
    page, = state["settings"]["pages"]
    check(provider["id"] == page["id"] == owner and page["config"]["gain"] == 3, "viewer defaults")
    check(test.run(test.empty, pixels=frame).stdout == adjust(frame, 3), "viewer alone")

    wrapped = wrapper(test, "wrapped")
    check(not test.manage(wrapped, "state")["choices"], "compatible filters should compose")
    run = test.run(wrapped, pixels=frame)
    check(run.stdout == marked(3), "decorator must call the viewer exactly once")
    order = [b"viewer open", b"decorator open", b"decorator close", b"viewer close"]
    check([line for line in run.stderr.splitlines() if line in order] == order, run.stderr)
    with test.running(wrapped, frame, marked(3)):
        test.manage(wrapped, "save-settings", owner, page["revision"], '{"gain":9}')
        check(test.run(wrapped, pixels=frame).stdout == marked(9), "viewer gain after reopening")
        stale = test.run(wrapped, "save-settings", owner, page["revision"], "{}", status=6)
        check(b"stale_settings" in stale.stderr, "accepted old viewer settings revision")

    mismatch = wrapper(test, "mismatch", requires="^2")
    question, = test.manage(mismatch, "state")["choices"]
    unwrapped = test.run(mismatch, pixels=frame)
    check(question["needed"] and unwrapped.stdout == adjust(frame, 9) and
          b"decorator bind" not in unwrapped.stderr, "ignored decorator version requirement")

    # A plain binding competes with the entire stack. The owner runs alone until chosen.
    combined = wrapper(test, "combined", levels=levels)
    question, = test.manage(combined, "state")["choices"]
    check(question["needed"] and question["active"] == [owner], "viewer should stay incumbent")
    with test.running(combined, frame, adjust(frame, 9)):
        test.manage(combined, "choose", "video-filter", LEVELS)
        replaced = test.run(combined, pixels=frame)
        check(replaced.stdout == adjust(frame, 13) and b"viewer bind" not in replaced.stderr and
              b"decorator bind" not in replaced.stderr, "replaced stack was loaded")
    test.manage(combined, "choose", "video-filter", owner)
    check(test.run(combined, pixels=frame).stdout == marked(9), "restore viewer with decorator")

    failure = test.run(wrapper(test, "failure", "-DFAIL_WRAPPER"), pixels=frame * 2)
    check(failure.stdout == adjust(frame, 9) and failure.stderr.count(b"Filter failed") == 1,
          "discard partial output and use the viewer on the next frame")
    page, = test.manage(test.empty, "state")["settings"]["pages"]
    test.manage(test.empty, "save-settings", owner, page["revision"], '{"enabled":false}')
    off = test.run(test.empty, pixels=frame)
    check(off.stdout == frame and b"viewer bind" not in off.stderr, "disabled viewer loaded")
    print("PASS linked viewer default, packaged decorator, replacement, settings, cleanup and fallback.")


def contracts(test, levels):
    package = test.work / "contracts"
    package.mkdir(0o700)
    shutil.copyfile(levels / "video-filter.json", package / "video-filter.levels.json")
    shutil.copyfile(levels / (LEVELS + EXT), package / (LEVELS + EXT))
    for role, name in (("filter", "wrapper"), ("render", "probe")):
        slot = "video-" + role
        provider = f"core.{slot}.{name}"
        binding = {"id": provider, "name": name, "contract": slot + "/1", "version": "1.0.0"}
        if name == "wrapper":
            binding["supports"] = {LEVELS: "^1"}
        (package / f"{slot}.{name}.json").write_text(json.dumps(binding), encoding="utf-8")
        sp.check_call([*test.cc, *SHARED, "-DTEST_" + role.upper(), HERE / "contracts.c",
                       "-o", package / (provider + EXT)])
    test.seal(package)
    app = test.work / ("contracts.exe" if WIN else "check-contracts")
    sp.check_call([*test.cc, HERE / "contracts.c", *test.link, "-o", app])
    result = sp.run([*test.viewer[:-1], app, test.data, package],
                    env=test.env, timeout=30, capture_output=True)
    check(result.returncode == 0 and result.stderr.count(b"probe open") ==
          result.stderr.count(b"probe close") == 3, result.stderr)
    print("PASS native preflight, linked audio feedback, renderer metadata, session ownership and filter fallback.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk", type=Path, default=HERE.parents[1],
                        help="SDK root when building the viewer outside the SDK checkout")
    parser.add_argument("--library", type=Path, required=True, help="full path to the SDK plugin manager library")
    parser.add_argument("--helper", type=Path, help="Also test the standalone desktop companion")
    parser.add_argument("--draw", choices=("gl", "gles", "gl21", "d3d11"))
    parser.add_argument("--offline", action="store_true", help="use pipes for all checks, no loopback socket")
    parser.add_argument("--android-runner", help="runner for the NDK-compiled Android ARM64 viewer")
    args = parser.parse_args()
    if args.draw and (args.android_runner or WIN != (args.draw == "d3d11")):
        parser.error("Use --draw d3d11 on Windows, GL modes on Linux or macOS, and no --draw under QEMU")
    if args.draw and MAC and args.draw != "gl21":
        parser.error("Use --draw gl21 for SDL on macOS")

    with tempfile.TemporaryDirectory(prefix="SDK viewer ") as tmp, ExitStack() as cleanup:
        test = Example(args, Path(tmp).resolve(), cleanup)
        packet = clip(test.sdk)
        raw = sp.check_output(decoder("pipe:0"), input=packet, timeout=90)
        check(len(raw) == 60 * FRAME, "expected 60 decoded 720p frames")
        levels = filters(test, raw, packet, args.offline)
        signed_operations(test, levels, raw[:FRAME])
        providers(test, levels, raw[:FRAME])
        contracts(test, levels)
        linked_owner(test, levels, raw[:FRAME])
        if args.helper:
            companion(test, levels, args.helper.resolve(strict=True), raw[:FRAME])
        if args.draw:
            drawing(test, args.draw, raw)


if __name__ == "__main__":
    main()

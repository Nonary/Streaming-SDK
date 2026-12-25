#!/usr/bin/env python3
"""SDK protocol tests on Linux (X11 or --wayland) and macOS (focused Cocoa window)."""
import argparse
import json
import os
from pathlib import Path
import shutil
import secrets
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
MACOS = sys.platform == "darwin"
SHARED = ["-dynamiclib"] if MACOS else ["-shared", "-fPIC", "-Wl,-z,defs"]
SUFFIX = ".dylib" if MACOS else ".so"
NATIVE = ROOT / "runtime/native"
AUDIO = struct.pack("<12f", *range(12)) * 100
OTHER = b"custom\0payload"
TICKET = b"example\0handoff\xff" + secrets.token_bytes(24)
ADDRESS = "example:room"
APP = "painting/demo"
DISCOVERY = {"address": ADDRESS, "name": "Studio"}
IDENTITY = "room-server"
REPLACEMENT = "room-replacement"
with (ROOT / "runtime/assets/sweep-720p.h264au").open("rb") as clip:
    KEY = clip.read(int.from_bytes(clip.read(4), "big"))


def packet(data):
    return struct.pack(">I", len(data)) + data


class Peer(socketserver.StreamRequestHandler):
    def send(self, data):
        self.wfile.write(packet(data))

    def read(self):
        name = bytearray()
        while True:
            b = self.rfile.read(1)
            if not b:
                raise EOFError
            if b == b"\0":
                break
            name.extend(b)
        n, = struct.unpack(">I", self.rfile.read(4))
        return name.decode(), self.rfile.read(n)

    def handle(self):
        self.connection.settimeout(8)
        try:
            self.serve()
        except Exception as e:
            self.server.errors.append(repr(e))
            raise

    def matches_selection(self, op, identity):
        accepted = self.server.paired and identity == self.server.identity
        if self.server.external:
            self.server.selections.append((op, identity, accepted))
        return accepted

    def serve(self):
        op, data = self.read()
        self.server.ops.append(op)
        if op == "discover":
            self.send(b"+" + json.dumps({"hosts": [DISCOVERY]}).encode())
        elif op in ("pair", "ui-pair-v1"):
            assert json.loads(data) == [ADDRESS]
            self.server.paired = True
            self.send(b"+room joined")
        elif op == "ui-status-v1":
            assert json.loads(data) == [ADDRESS]
            # The external viewer rechecks status with a running app selected.
            # Simulate a different paired host at the same address and app ID.
            if self.server.external and self.server.running:
                self.server.identity = REPLACEMENT
            identity = self.server.identity.encode().hex().encode()
            self.send(b"+paired " + identity if self.server.paired else b"+candidate -")
        elif op == "ui-library-v3":
            assert json.loads(data) == [ADDRESS] and self.server.paired
            busy = self.server.running
            self.send(b"+" + json.dumps({"identity": self.server.identity, "name": "Room", "idle": not busy,
                                         "apps": [{"id": APP, "name": "Paint", "running": busy}]}).encode())
        elif op in ("ui-cover-v2", "ui-quit-session-v1"):
            address, app, identity = json.loads(data)
            assert (address, app) == (ADDRESS, APP)
            if not self.matches_selection(op, bytes.fromhex(identity).decode()):
                return self.send(b"-")
            if op == "ui-cover-v2":
                self.send(b"+art\0work")
            else:
                assert self.server.running
                self.server.running = False
                self.send(b"+stopped")
        elif op == "list-apps":
            assert json.loads(data) == [ADDRESS] and self.server.paired
            self.send(b"+" + APP.encode() + b"\tPainting")
        elif op == "authorize":
            request = json.loads(data)
            assert (request["address"], request["app"]) == (ADDRESS, APP)
            if not self.matches_selection(op, request["host"]):
                return self.send(b"-")
            self.server.offer = data
            self.send(b"+" + TICKET)
        else:
            assert (op, data) == ("enter", TICKET)
            assert self.read() == ("offer", self.server.offer)
            self.session()

    def session(self):
        mode = self.server.mode
        request = json.loads(self.server.offer)
        if self.server.external:
            assert request["mode"] == {"width": 1280, "height": 720, "fps": 60}
            assert request["profile"] == "h264" and request["host_speakers"]
            assert request["channel_mask"] == "0x33" and request["channels"] is None
            assert request["resume"] == self.server.running
            self.server.running = True
        elif self.server.embedded:
            assert request["mode"] == {"width": 1280, "height": 720, "fps": 60}
            assert request["channels"] == 2 and request["invocation"] is None
        else:
            assert request["bitrate_kbps"] == 7000000000 and request["channels"] == 300
            assert request["invocation"] == {"room": 17}
        assert request["viewer"]["max_video_bytes"] >= len(KEY)
        if mode == "bad":
            self.send(b'{"video":{"width":0,"height":720,"fps":60,"profile":"h264"}}')
            assert self.rfile.read(1) == b""
            return
        if mode in ("live", "feedback"):
            self.send(b'{"video":{"width":1280,"height":720,"fps":60,"profile":"h264"}}')
        else:
            self.send(b'{"video":null}')
        if mode == "decline":
            assert self.rfile.read(1) == b""
            return
        assert self.read() == ("ready", b"")
        if mode == "live":
            self.send(b"V" + KEY)
            self.send(b"A" + AUDIO)
            self.send(b"D" + OTHER)
        elif mode == "feedback":
            self.send(b"V" + KEY)
        elif mode == "abort":
            self.send(b"?")
        elif mode == "headless":
            self.send(b"D" + OTHER)
            self.send(b"Q")
        elif mode == "pcm":
            self.send(b"S" + bytes(2048))
            time.sleep(.1)
            self.send(b"Q")
        elif mode == "cancel":
            self.server.ready.set()
        elif mode == "invalid":
            self.send(b"Ainvalid")
        while True:
            op, data = self.read()
            if op == "stop":
                self.server.done.set()
                return
            if op == "refresh-required":
                self.server.rejected_delta = True
                continue
            assert op == "event"
            event = json.loads(data)
            self.server.events.append(event)
            if mode == "feedback":
                if event["kind"] == "presented":
                    # Avoid colliding with the mapper pulse in the one-slot mailbox.
                    assert self.server.wait_pulse("desktop")
                    self.send(b"F" + bytes(64))
                    assert self.server.wait_pulse("audio")
                    self.send(b"Q")
                continue
            if event["kind"] == "presented" and event["count"] == 1:
                if self.server.wait_pulse:
                    # Presentation can arrive before the mapper's first poll.
                    # Drain the one-slot mailbox before the session writes to it.
                    assert self.server.wait_pulse("desktop"), "focused mapper pulse missing"
                self.send(b"B")
                self.send(b"X")
                self.send(b"P" + KEY)
            elif event["kind"] == "refresh":
                self.send(b"K" + KEY)
            elif event["kind"] == "presented" and event["count"] >= 2:
                time.sleep(.1)
                self.send(b"Q")


def build_consumer(work):
    # Keep the dependency boundary observable. No Tsuki, build.rs or SDK workspace.
    source = work / "viewer"
    source.mkdir()
    shutil.copyfile(ROOT / "runtime/tests/fixtures/consumer.rs", source / "main.rs")
    (source / "Cargo.toml").write_text(f'''[workspace]
[package]
name = "example-viewer"
version = "0.1.0"
edition = "2024"
[[bin]]
name = "player"
path = "main.rs"
[dependencies]
streaming-client = {{ path = {json.dumps(str(ROOT / "runtime"))} }}
''')
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "examples/client/target")).resolve()
    subprocess.run(["cargo", "build", "--offline", "--target-dir", target],
                   check=True, cwd=source)
    return target / "debug/player"


def cocoa_viewer(root, exe, args, env, *, embedded=False):
    """Launch the actual client through Launch Services so Cocoa can give it focus."""
    import plistlib

    launch = Path(tempfile.mkdtemp(dir=root))
    app = launch / "SDK Playback Test.app"
    contents = app / "Contents"
    binaries = contents / "MacOS"
    binaries.mkdir(parents=True)
    with (contents / "Info.plist").open("wb") as output:
        plistlib.dump({
            "CFBundleExecutable": exe.name, "CFBundleName": "SDK Playback Test",
            "CFBundleIdentifier": "org.example.sdkfixture.app" + secrets.token_hex(8),
            "CFBundleVersion": "1", "CFBundlePackageType": "APPL",
            "NSHighResolutionCapable": True,
        }, output)
    os.link(exe, binaries / exe.name)
    # Reproduce the explicit bundle layout and invalid portable marker of the
    # embedded consumer. The CLI uses its normal portable package instead.
    if embedded:
        (binaries / "portable.dat").mkdir(mode=0o700)
        (contents / "private").mkdir(mode=0o700)
    else:
        (binaries / "portable.dat").touch()
    shutil.copytree(root / "core-plugins", (contents if embedded else binaries) / "core-plugins")

    stdout, stderr = launch / "stdout", launch / "stderr"
    stdout.touch()
    stderr.touch()
    cmd = ["/usr/bin/open", "-n", "-W", app, "--stdout", stdout, "--stderr", stderr]
    for key in ("HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "TEST_PORT", "TEST_LOG",
                "SDL_VIDEODRIVER", "SDL_AUDIODRIVER", "M7_TEST_AUDIO_PATH", "M7_TEST_OUTPUT",
                "M7_TEST_HELD_KEY", "M7_TEST_PRIMARY", "M7_TEST_PULSE", "M7_TEST_VIEW_PULSE"):
        if key in env:
            cmd.extend(["--env", f"{key}={env[key]}"])
    subprocess.run([*cmd, "--args", *args], check=True, timeout=30)
    # open reports launch status. Verify that the viewer actually finished.
    text, errors = stdout.read_text(), stderr.read_text()
    marker = "Embedded viewer completed." if embedded else "local decoder and SDL window released"
    assert marker in text and '"level":"error"' not in errors, (text, errors)
    assert "foreground: true" in text, "The Cocoa test window needs a focused desktop"
    return text


def test(root, peer, backend, standalone, consumer, *, wayland=False):
    exe = root / backend.name
    shutil.copy2(backend, exe)
    (root / "portable.dat").touch()
    plugins = root / "core-plugins"
    plugins.mkdir(mode=0o700)
    # Only distributable SDK headers and third-party source, no source-tree
    # include path, no backend linkage, no private host symbols.
    shutil.copytree(ROOT / "client/include", root / "sdk")
    log, pad, payload = root / "log", root / "pad", root / "payload"
    audio = root / "audio"
    env = dict(os.environ, HOME=str(root), M7_TEST_AUDIO_PATH=str(audio), M7_TEST_PRIMARY="1", M7_TEST_HELD_KEY="1", XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), TEST_LOG=str(log), M7_TEST_OUTPUT=str(payload),
               TEST_PORT=str(peer.server_address[1]), SDL_VIDEODRIVER="wayland" if wayland else ("cocoa" if MACOS else "x11"),
               SDL_AUDIODRIVER="dummy",
               LIBGL_ALWAYS_SOFTWARE="1")

    def bind(slot, source, *extra):
        name = f"core.{slot}.test"
        shutil.copyfile(NATIVE / "tests" / source, root / source)
        subprocess.run(["cc", "-std=c11", "-I", "sdk", *SHARED, "-Wall", "-Wextra",
                        "-Werror", f'-DSLOT="{slot}"', *extra, source,
                        "-o", plugins / f"{name}{SUFFIX}"], check=True, cwd=root)
        (plugins / f"{slot}.json").write_text(json.dumps(
            {"id": name, "name": slot, "contract": f"{slot}/1"}))

    def wait_pulse(source):
        deadline = time.monotonic() + 2
        while time.monotonic() < deadline:
            if source in pad.read_text().splitlines():
                return True
            time.sleep(.005)
        return False

    def run(*args, fail=None, **extra):
        if MACOS and fail is None and args[0] in ("stream", "watch") and peer.mode in ("live", "feedback"):
            text = cocoa_viewer(root, exe, args, dict(env, **extra))
            assert not peer.errors, peer.errors
            return text
        r = subprocess.run([exe, *args], cwd=root, env=dict(env, **extra), text=True,
                           timeout=18, capture_output=True)
        assert (r.returncode == 0 if fail is None else r.returncode > 0 and fail in r.stderr), r
        assert not peer.errors, peer.errors
        return r.stdout

    stock = run("plugins", "list")
    assert "core.host-provider.gamestream" in stock and "core.session-provider.gamestream" in stock
    if standalone:
        assert "_nvstream._tcp.local." in run("browse")
    bind("host-provider", "stream_provider.c")
    run("list-apps", ADDRESS, fail="must be selected together")
    bind("session-provider", "stream_provider.c")
    bind("controller-source", "provider_extensions.c", f'-DRESULT="{pad}"')
    bind("desktop-input", "provider_extensions.c")
    for slot in ["audio-output", "data-output"]:
        bind(slot, "data_output.c", '-DSUFFIX="test"')
    assert "checked 6" in run("plugins", "check-media")
    run("plugins", "check-media", fail="short protocol", TEST_SHORT="1")
    run("plugins", "check-media", fail="missing session event", TEST_NO_EVENT="1")
    alternate = run("plugins", "list")
    assert "core.session-provider.gamestream" not in alternate and "core.common-c" not in alternate
    assert json.loads(run("discover"))["hosts"] == [DISCOVERY]
    args = ["stream", ADDRESS, APP, "--channels=300", "--bitrate=7000000000",
            "--invocation=" + b'{"room":17}'.hex(), "--library-host=" + IDENTITY.encode().hex()]
    run(*args, fail="failed authorize")
    assert run("ui-status-v1", ADDRESS) == "candidate -"
    if standalone:
        assert ADDRESS in run("browse")
        assert run("status", ADDRESS).strip() == "Candidate"
    assert "joined" in run("pair", ADDRESS)
    assert run("ui-status-v1", ADDRESS) == "paired " + IDENTITY.encode().hex()
    assert json.loads(run("ui-library-v3", ADDRESS))["apps"][0]["id"] == APP
    assert APP in run("list-apps", ADDRESS)
    if standalone:
        assert run("status", ADDRESS).strip() == f'Paired("{IDENTITY}")'
        assert APP in run("library", ADDRESS)
        run("watch", ADDRESS, "unknown", fail="app absent")
        assert "enter" not in peer.ops
    run(*args[:-1], "--library-host=616263", fail="failed authorize")
    assert "enter" not in peer.ops
    peer.mode = "decline"
    log.write_text("")
    run(*args, fail="session start failed", TEST_DECLINE_START="1")
    assert log.read_text().splitlines()[-2:] == ["session-provider start", "session-provider close"]
    for mode, failure in [("bad", "mode outside"), ("headless", None), ("abort", "pump failed"),
                          ("invalid", "pump failed"), ("cancel", None), ("live", None)]:
        peer.mode = mode
        peer.done.clear()
        log.write_text("")
        payload.write_bytes(b"")
        if mode == "cancel":
            with subprocess.Popen([exe, *args, "--launcher-pipe"], cwd=root, env=env,
                                  stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as proc:
                assert peer.ready.wait(4)
                out, err = proc.communicate(timeout=4)
                assert proc.returncode == 0, (out, err)
        else:
            if mode == "live":
                peer.wait_pulse = wait_pulse
                pad.write_text("")
                out = run(*args, M7_TEST_PULSE="1")
                peer.wait_pulse = None
            else:
                out = run(*args, fail=failure)
        events = log.read_text().splitlines()
        for role in ["host-provider", "session-provider"]:
            assert events.count(role+" open") == events.count(role+" close") == 1, events
        if mode == "bad":
            assert "session-provider start" not in events
            continue
        assert peer.done.wait(2), peer.errors
        assert events[-2:] == ["session-provider stop", "session-provider close"], events
        if mode == "headless":
            assert payload.read_bytes() == OTHER and "video totals" not in out
        if mode == "live":
            assert "video totals: access units 2, decoded 2, submitted 2" in out, out
            assert payload.read_bytes() == OTHER
            assert "session-provider clock" in events
            assert audio.read_bytes() == AUDIO
            delivered = pad.read_text().splitlines()
            assert delivered.count("desktop") == delivered.count("local") == 1, delivered
            assert any(e["kind"] == "pad" and e["active"] and e["state"]["buttons"] == 4096 for e in peer.events)
            assert [e["down"] for e in peer.events if e["kind"] == "key" and e["code"] == 65] == [True, False], peer.events
            assert any(e["kind"] == "refresh" for e in peer.events) and peer.rejected_delta
            assert any(e["kind"] == "pad" and not e["active"] for e in peer.events)
    if wayland:
        # Logging must reuse the already active pacing and timing tracker.
        for verbose in (False, True):
            peer.done.clear()
            feed = root / f"timing-{verbose}.jsonl"
            flags = ["--wayland-feedback"] if verbose else []
            out = run(*args, "--presentation=windowed,1,0", "--ultra-low-latency",
                      f"--timing-feed={feed}", *flags)
            assert peer.done.wait(2) and feed.stat().st_size, out
            assert "[ullm] peak pending=1" in out and out.count("[wayland] totals requested=") == 1, out
            for event in ("requested", "presented"):
                assert (f"[wayland] {event} frame=" in out) == verbose, out
        print("Wayland per-frame logging verified with scheduled pacing and timing feed.")
    if standalone:
        # Bind the application's embedded session to the selected catalog identity.
        peer.embedded = True
        peer.done.clear()
        audio.write_bytes(b"")
        payload.write_bytes(b"")
        out = run("watch", ADDRESS, APP)
        assert peer.done.wait(2), peer.errors
        assert "video totals: access units 2, decoded 2, submitted 2" in out, out
        assert audio.read_bytes() == AUDIO and payload.read_bytes() == OTHER
        peer.embedded = False
        print("Standalone embedded catalog and stream submitted both pictures and received audio and data.")
    if consumer:
        peer.external, peer.paired = True, False
        peer.selections = []
        peer.events.clear()
        peer.ops.clear()
        peer.done.clear()
        audio.write_bytes(b"")
        payload.write_bytes(b"")
        # The independent app must consult its own explicit bundle and data
        # roots, even with a misleading marker next to the executable.
        player = root / "bin" / consumer.name
        player.parent.mkdir(mode=0o700)
        (player.parent / "portable.dat").mkdir(mode=0o700)
        (root / "private").mkdir(mode=0o700)
        shutil.copy2(consumer, player)
        if MACOS:
            out = cocoa_viewer(root, player, [], env, embedded=True)
        else:
            proc = subprocess.run([player], cwd=root, env=env, text=True,
                                  capture_output=True, timeout=30)
            assert proc.returncode == 0, proc
            out = proc.stdout
        assert peer.done.wait(2) and not peer.errors, peer.errors
        assert out.count("video totals: access units 2, decoded 2, submitted 2") == 2, out
        assert "Embedded viewer completed." in out, out
        assert audio.read_bytes() and payload.read_bytes()
        assert peer.ops.count("ui-pair-v1") == 1
        assert peer.selections == [
            ("ui-cover-v2", IDENTITY, True),
            ("authorize", IDENTITY, True),
            ("authorize", IDENTITY, True),
            ("ui-cover-v2", IDENTITY, False),
            ("ui-quit-session-v1", IDENTITY, False),
            ("authorize", IDENTITY, False),
            ("ui-cover-v2", REPLACEMENT, True),
            ("ui-quit-session-v1", REPLACEMENT, True),
        ], peer.selections
        assert peer.ops.count("enter") == 2 and not peer.running, peer.ops
        assert any(e["kind"] == "pad" and e["active"] and e["state"]["buttons"] == 8192
                   for e in peer.events), peer.events
        peer.external = False
        peer.identity = IDENTITY
        print("Independent embedded viewer paired, loaded artwork, played, resumed and quit.")
        print("Stale catalog refused for artwork, quit and resume. Only two sessions entered.")
    # Exercise the real launcher bridge too when its Unix test binary is available.
    if bridge := os.environ.get("M7_TEST_STREAM_BRIDGE"):
        peer.paired = False
        peer.done.clear()
        peer.events.clear()
        subprocess.run([Path(bridge).resolve(), "providerPlayback"], cwd=root,
                       env=dict(env, M7_TEST_STREAM_BACKEND=str(exe)), timeout=24, check=True)
        assert peer.done.wait(2) and "ui-pair-v1" in peer.ops
        assert any(e["kind"] == "presented" and e["count"] >= 2 for e in peer.events)
    # Observe mapper and sink pulses at the controller, without an explicit
    # session feedback request. Check the callback count separately as
    # concurrent pulses can coalesce before the viewer drains them.
    peer.wait_pulse = wait_pulse
    peer.mode = "feedback"
    polls = root / "polls"
    bind("audio-output", "provider_extensions.c", f'-DRESULT="{polls}"')
    for sink in ({}, {"M7_TEST_VIEW_PULSE": "1"}):
        peer.done.clear()
        pad.write_text("")
        polls.write_text("")
        run(*args, M7_TEST_PULSE="1", **sink)
        assert peer.done.wait(2), peer.errors
        assert polls.read_text().splitlines() == ["open", "poll", "close"]
        delivered = pad.read_text().splitlines()
        assert delivered.count("desktop") == delivered.count("audio") == 1, delivered
    print("Focused mapper, PCM and data-view feedback delivered once per accepted block.")

    # Without either the custom output or a display, the session can play
    # ordinary PCM through the built-in SDL output. No video resources needed.
    (plugins / "audio-output.json").rename(root / "saved-audio.json")
    peer.mode = "pcm"
    peer.done.clear()
    pcm = subprocess.run([exe, *args], cwd=root, text=True, timeout=5, capture_output=True,
                         env=dict(env, SDL_VIDEODRIVER="unavailable"))
    assert pcm.returncode == 0 and "channels=1 rate=32000" in pcm.stderr, pcm
    assert peer.done.wait(2)
    assert not list(root.rglob("*.pair"))
    assert not peer.errors, peer.errors
    print("Public SDK alternate TCP protocol passed. Two pictures decoded and submitted, "
          "audio and data verified byte-for-byte, controller input, feedback, refresh, "
          "session-only data, refusal, error and cancellation verified.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", type=Path, nargs="?")
    parser.add_argument("--wayland", action="store_true",
                        help="use a Wayland compositor with wp_presentation and check feedback logging")
    parser.add_argument("--external", action="store_true",
                        help="also build and run a temporary one-dependency Rust consumer offline")
    args = parser.parse_args()
    selected = args.backend
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "examples/client/target"))
    backend = (selected or target / "debug/standalone-client").resolve(strict=True)
    with tempfile.TemporaryDirectory() as temp, socketserver.TCPServer(("127.0.0.1", 0), Peer) as peer:
        consumer = build_consumer(Path(temp)) if args.external else None
        peer.running = peer.external = peer.embedded = peer.paired = peer.rejected_delta = False
        peer.identity = IDENTITY
        peer.wait_pulse = None
        peer.events, peer.ops, peer.errors = [], [], []
        peer.done, peer.ready = threading.Event(), threading.Event()
        worker = threading.Thread(target=peer.serve_forever, daemon=True)
        worker.start()
        try:
            test(Path(temp), peer, backend, selected is None, consumer, wayland=args.wayland)
        finally:
            peer.shutdown()
            worker.join()


if __name__ == "__main__":
    main()

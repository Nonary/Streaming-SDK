#!/usr/bin/env python3
"""Linux public SDK protocol substitution test. Run with X11 or Xvfb."""
import argparse
import json
import os
from pathlib import Path
import shutil
import secrets
import socketserver
import struct
import subprocess
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
NATIVE = ROOT / "runtime/native"
AUDIO = struct.pack("<12f", *range(12)) * 100
OTHER = b"custom\0payload"
TICKET = b"example\0handoff\xff" + secrets.token_bytes(24)
ADDRESS = "example:room"
APP = "painting/demo"
NAME = "room-server"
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

    def serve(self):
        op, data = self.read()
        self.server.ops.append(op)
        if op == "discover":
            self.send(b"+" + json.dumps({"hosts": [{"address": ADDRESS, "name": NAME}]}).encode())
        elif op in ("pair", "ui-pair-v1"):
            assert json.loads(data) == [ADDRESS]
            self.server.paired = True
            self.send(b"+room joined")
        elif op == "ui-status-v1":
            assert json.loads(data) == [ADDRESS]
            self.send(b"+paired " + NAME.encode().hex().encode() if self.server.paired else b"+candidate -")
        elif op == "ui-library-v3":
            assert json.loads(data) == [ADDRESS] and self.server.paired
            self.send(b"+" + json.dumps({"identity": NAME, "name": "Room", "idle": True,
                                         "apps": [{"id": APP, "name": "Paint", "running": False}]}).encode())
        elif op == "list-apps":
            assert json.loads(data) == [ADDRESS] and self.server.paired
            self.send(b"+" + APP.encode() + b"\tPainting")
        elif op == "authorize":
            request = json.loads(data)
            ok = (self.server.paired and request["address"] == ADDRESS and
                  request["host"] == (None if self.server.embedded else NAME) and request["app"] == APP)
            self.server.offer = data
            self.send(b"+" + TICKET if ok else b"-")
        else:
            assert (op, data) == ("enter", TICKET)
            assert self.read() == ("offer", self.server.offer)
            self.session()

    def session(self):
        mode = self.server.mode
        request = json.loads(self.server.offer)
        if self.server.embedded:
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
        if mode == "live":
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
            if event["kind"] == "presented" and event["count"] == 1:
                self.send(b"B")
                self.send(b"X")
                self.send(b"P" + KEY)
            elif event["kind"] == "refresh":
                self.send(b"K" + KEY)
            elif event["kind"] == "presented" and event["count"] >= 2:
                time.sleep(.1)
                self.send(b"Q")


def test(root, peer, backend, standalone):
    exe = root / backend.name
    shutil.copy2(backend, exe)
    (root / "portable.dat").touch()
    plugins = root / "core-plugins"
    plugins.mkdir()
    # Only distributable SDK headers and third-party source, no source-tree
    # include path, no backend linkage, no private host symbols.
    shutil.copytree(ROOT / "client/include", root / "sdk")
    log, pad, payload = root / "log", root / "pad", root / "payload"
    audio = root / "audio"
    env = dict(os.environ, HOME=str(root), M7_TEST_AUDIO_PATH=str(audio), M7_TEST_PRIMARY="1", M7_TEST_HELD_KEY="1", XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), TEST_LOG=str(log), M7_TEST_OUTPUT=str(payload),
               TEST_PORT=str(peer.server_address[1]), SDL_VIDEODRIVER="x11", SDL_AUDIODRIVER="dummy",
               LIBGL_ALWAYS_SOFTWARE="1")

    def bind(slot, source, *extra):
        name = f"core.{slot}.test"
        shutil.copyfile(NATIVE / "tests" / source, root / source)
        subprocess.run(["cc", "-std=c11", "-I", "sdk", "-shared", "-fPIC", "-Wall", "-Wextra",
                        "-Werror", "-Wl,-z,defs", f'-DSLOT="{slot}"', *extra, source,
                        "-o", plugins / f"{name}.so"], check=True, cwd=root)
        (plugins / f"{slot}.json").write_text(json.dumps(
            {"id": name, "name": slot, "contract": f"{slot}/1"}))

    def run(*args, fail=None, **extra):
        r = subprocess.run([exe, *args], cwd=root, env=dict(env, **extra), text=True,
                           timeout=18, capture_output=True)
        assert (r.returncode == 0 if fail is None else r.returncode > 0 and fail in r.stderr), r
        assert not peer.errors, peer.errors
        return r.stdout

    stock = run("plugins", "list")
    assert "core.host-provider.gamestream" in stock and "core.session-provider.gamestream" in stock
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
    assert json.loads(run("discover"))["hosts"][0]["address"] == ADDRESS
    args = ["stream", ADDRESS, APP, "--channels=300", "--bitrate=7000000000",
            "--invocation=" + b'{"room":17}'.hex(), "--library-host=" + NAME.encode().hex()]
    run(*args, fail="failed authorize")
    assert run("ui-status-v1", ADDRESS) == "candidate -"
    assert "joined" in run("pair", ADDRESS)
    assert run("ui-status-v1", ADDRESS) == "paired " + NAME.encode().hex()
    assert json.loads(run("ui-library-v3", ADDRESS))["apps"][0]["id"] == APP
    assert APP in run("list-apps", ADDRESS)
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
            assert "local" in pad.read_text().splitlines(), pad.read_text()
            assert any(e["kind"] == "pad" and e["active"] and e["state"]["buttons"] == 4096 for e in peer.events)
            assert [e["down"] for e in peer.events if e["kind"] == "key" and e["code"] == 65] == [True, False], peer.events
            assert any(e["kind"] == "refresh" for e in peer.events) and peer.rejected_delta
            assert any(e["kind"] == "pad" and not e["active"] for e in peer.events)
    if standalone:
        # Exercise the consuming application's Client::stream call directly.
        peer.embedded = True
        peer.done.clear()
        audio.write_bytes(b"")
        payload.write_bytes(b"")
        out = run("watch", ADDRESS, APP)
        assert peer.done.wait(2), peer.errors
        assert "video totals: access units 2, decoded 2, submitted 2" in out, out
        assert audio.read_bytes() == AUDIO and payload.read_bytes() == OTHER
        peer.embedded = False
        print("Standalone embedded Client::stream submitted both pictures and received audio and data.")
    # Exercise the real launcher bridge too when its Unix test binary is available.
    if bridge := os.environ.get("M7_TEST_STREAM_BRIDGE"):
        peer.paired = False
        peer.done.clear()
        peer.events.clear()
        subprocess.run([Path(bridge).resolve(), "providerPlayback"], cwd=root,
                       env=dict(env, M7_TEST_STREAM_BACKEND=str(exe)), timeout=24, check=True)
        assert peer.done.wait(2) and "ui-pair-v1" in peer.ops
        assert any(e["kind"] == "presented" and e["count"] >= 2 for e in peer.events)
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
    selected = parser.parse_args().backend
    backend = (selected or ROOT / "examples/client/target/debug/standalone-client").resolve(strict=True)
    with tempfile.TemporaryDirectory() as temp, socketserver.TCPServer(("127.0.0.1", 0), Peer) as peer:
        peer.embedded = peer.paired = peer.rejected_delta = False
        peer.events, peer.ops, peer.errors = [], [], []
        peer.done, peer.ready = threading.Event(), threading.Event()
        worker = threading.Thread(target=peer.serve_forever, daemon=True)
        worker.start()
        try:
            test(Path(temp), peer, backend, selected is None)
        finally:
            peer.shutdown()
            worker.join()


if __name__ == "__main__":
    main()

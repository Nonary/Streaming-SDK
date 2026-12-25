#!/usr/bin/env python3
"""SDK consumer tests on Linux (X11 or Xvfb) and macOS (Cocoa desktop).

Only public package files, headers, executable commands and a disposable peer.
The peer ends the session at ANNOUNCE. Post-connect callbacks use a C driver
with synthetic observations. No installed profile or hardware is needed.
"""
from http.server import HTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit
import io
import json
import os
import runpy
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time


ROOT = Path(__file__).resolve().parents[2]
MACOS = sys.platform == "darwin"
SHARED = ["-dynamiclib"] if MACOS else ["-shared", "-fPIC", "-Wl,-z,defs"]
SUFFIX = ".dylib" if MACOS else ".so"
TESTS = ROOT / "runtime/tests"
NATIVE = ROOT / "runtime/native/tests"
INCLUDE = ROOT / "client/include"
FIXTURE = runpy.run_path(str(TESTS / "test-client-protocol.py"))
HOST = FIXTURE["HOST"].encode().hex()
RATE = "x-ml-video.clientRefreshRateUhz"
MIB = 1 << 20
DATA = bytes(range(256)) * 8192
CASES = set()


def passed(*cases):
    CASES.update(cases)
    print("Passed", *cases, flush=True)


def route(path, method="GET", *, name=None, scope="paired", limit=1024, **kwargs):
    if method != "GET":
        kwargs.setdefault("content_type", "application/json")
        kwargs.setdefault("max_body", 1024)
    return dict(operation=name or path.split("/")[-1], path=path, method=method,
                scope=scope, write=method != "GET", max_reply=limit, **kwargs)


def message(kind, group=0, **kwargs):
    return dict(id=kind, max=kwargs.pop("max", 72), send=True, group=group,
                reliable=kwargs.pop("reliable", True), **kwargs)


def declarations():
    native = "api/native/v1/"
    routes = [
        route("vibebeam/monitors"),
        route(native + "hub/profiles/{id}", "PUT", name="save",
              response_headers=["X-Hub-Current-Revision"]),
        route(native + "hub/profiles/{id}", name="load", conditional_read=True),
        route(native + "library", query=["include"], stream=True, limit=4*MIB),
        route(native + "diagnostics"),
        route(native + "dvr/record", "POST", timeout_secs=120),
        route("api/virtual-display/resolution", "POST"),
        route("api/v2/clipboard/files/{id}/{index}", name="range", query=["offset", "length"],
              response_headers=["X-Clipboard-Offset", "X-Clipboard-SHA256"]),
        route("api/v2/clipboard/upload", "POST", stream=True, max_body=1 << 34,
              content_type="application/octet-stream", request_headers=["X-Clipboard-Origin"]),
        route("api/hestia/v1/session/prepare", "POST", scope="prepare", http_port_offset=1),
        route("api/hestia/v1/session/stop", "POST", scope="release", http_port_offset=1),
    ]
    for path in ("session/continue-here", "session/suspend", "library/add",
                 "stream/doctor/apply", "stream/doctor/undo", "stream/bitrate", "stream/feedback"):
        routes.append(route(native + path, "POST"))
    for method in ("GET", "POST"):
        routes.append(route(native + "clipboard/image", method, stream=True,
                            name="image-" + method, limit=64*MIB,
                            max_body=0 if method == "GET" else 64*MIB, content_type="image/png"))
    channels = [
        dict(offer="x-ss-general.featureFlags", mask=1 << 24, value=1 << 24, flags=1 << 24,
             answer={"x-ml-video.adaptiveBitrate": 1, "x-ml-video.abrMinBitrateKbps": 3000},
             messages=[message(0x55a0, reliable=False, exact=True, unsequenced=True)]),
        dict(offer="x-ss-video[0].fecControlVersion", value=1, priority=1,
             unless=dict(offer="x-rl-control", value=0x5539),
             answer={"x-ml-video.fecPercentage": -1, "x-ml-video.fecSummaryVersion": 1},
             messages=[message(0x5510)]),
        dict(offer="x-rl-control", value=0x554c, member=True,
             messages=[message(0x554c, receive=True)], answer={"x-ml-video.listMatched": 1}),
        dict(offer="x-test-phase", value=1, priority=2,
             answer={"x-ml-video.phaseMatched": 1}, messages=[message(0x5510)]),
        dict(offer="server.ServerCommand", messages=[message(0x3000, group=8)]),
        dict(offer="x-rl-control", value=0x5542, member=True,
             answer={"x-ml-video.cursorMatched": 1},
             messages=[message(0x5542, group=7, reliable=False, receive=True),
                       message(0x5542, group=8, variant=1)]),
    ]
    return dict(
        server_fields=["ServerCommand", "Permission", "UmbraCaps", "VirtualDisplayDriverReady",
                       "VirtualDisplayHdrCapable"], repeated=["ServerCommand"],
        list_limits={"ServerCommand": 32}, app_uuid="UUID", check_prepare=True,
        refresh_millihz=True, announce=[RATE], start_fields=["clientWarning", "clientWarningMessage"],
        instance=dict(source="hostsessionid", field="hostSessionId", echo="hostsessionid",
                      reject=["0"], require_start=True),
        parameters=[dict(on="resume", field=k, opaque=k == "vibeMonitor")
                    for k in ("vibeMonitor", "clientRefreshRateX100", "displayRefreshRateMillihertz")],
        routes=routes, transport=dict(samples=True, poll_ms=50, max_h264_level=31, channels=channels))


class Peer(FIXTURE["Peer"]):
    def reply(self, status, data, **headers):
        self.send_response(status)
        for k, v in headers.items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        path = urlsplit(self.path).path
        size = int(self.headers["Content-Length"])
        if path.endswith("/upload") or path.endswith("/image"):
            if path.endswith("/upload"):
                assert self.headers["X-Clipboard-Origin"] == "source" and size in (512*MIB, 1026*MIB)
            else:
                assert size == 64*MIB
            for _ in range(size // len(DATA)):
                assert self.rfile.read(len(DATA)) == DATA
            return self.reply(200, b"saved")
        body = self.rfile.read(size)
        if path.endswith("/record"):
            time.sleep(6)  # exceed the default five-second socket read budget
        assert self.headers["Content-Type"] == "application/json"
        self.server.posts.append((path, json.loads(body)))
        if path.endswith("/prepare"):
            return self.reply(200, self.server.prepared)
        self.reply(200, b'{"trial_id":"t1","status":true}')

    def do_PUT(self):
        assert self.headers["If-Match"] == '"1"'
        self.rfile.read(int(self.headers["Content-Length"]))
        self.reply(409, b'{"error":"conflict"}', **{"X-Hub-Current-Revision": "2"})

    def do_GET(self):
        url = urlsplit(self.path)
        s = self.server
        if url.path == "/serverinfo":
            state = "BUSY" if s.app else "FREE"
            body = (f"<hostname>Lab</hostname><uniqueid>fixture-host</uniqueid><state>TEST_SERVER_{state}</state>"
                    f"<currentgame>{s.app}</currentgame><appversion>7.1.431.-1</appversion><PairStatus>1</PairStatus>"
                    "<ServerCodecModeSupport>1</ServerCodecModeSupport><Permission>15</Permission>"
                    "<UmbraCaps>0x08</UmbraCaps><VirtualDisplayDriverReady>0</VirtualDisplayDriverReady>"
                    f"<VirtualDisplayHdrCapable>1</VirtualDisplayHdrCapable><hostsessionid>{s.instance}</hostsessionid>")
            body += "".join(f"<ServerCommand>C{i}</ServerCommand>" for i in range(s.count))
        elif url.path == "/applist":
            body = "<App><ID>42</ID><AppTitle>Play</AppTitle><UUID>abc-42</UUID></App>"
        elif url.path == "/vibebeam/monitors":
            body = "<monitor><id>{a-b}</id><name>Panel</name></monitor>"
        elif url.path.startswith("/api/v2/clipboard/files/"):
            return self.reply(200, b"AB", **{"X-Clipboard-SHA256": "0"*64, "X-Clipboard-Offset": "0"})
        elif url.path.endswith("/library"):
            assert parse_qs(url.query)["include"] == ["unadded"]
            return self.reply(200, b" "*(4*MIB-2) + b"[]")
        elif url.path.endswith("/image"):
            self.send_response(200)
            self.send_header("Content-Length", str(64*MIB))
            self.end_headers()
            for _ in range(64*MIB // len(DATA)):
                self.wfile.write(DATA)
            return
        elif url.path.endswith("/diagnostics"):
            return self.reply(200, b'{"sessions":[42]}')
        elif url.path.endswith("/profiles/A"):
            assert self.headers["If-None-Match"] == '"2"'
            return self.reply(304, b"", ETag='"2"')
        elif url.path in ("/resume", "/launch"):
            s.starts.append({k: v for k, v in parse_qs(url.query).items() if k in
                             ("hostSessionId", "appid", "appuuid", "vibeMonitor", "mode", "surroundAudioInfo",
                              "clientRefreshRateX100", "displayRefreshRateMillihertz")})
            tag = "resume" if url.path == "/resume" else "gamesession"
            body = (f"<{tag}>1</{tag}><hostsessionid>{s.instance}</hostsessionid>"
                    f"<sessionUrl0>rtsp://127.0.0.1:{s.port}/</sessionUrl0><clientWarning>display</clientWarning>"
                    "<clientWarningMessage>Guest output</clientWarningMessage>")
        else:
            return self.reply(404, b"")
        self.reply(200, f'<root status_code="200">{body}</root>'.encode())


def rtsp(tcp, udp, offer, answers):
    while True:
        try:
            conn, _ = tcp.accept()
        except OSError:
            return
        with conn, conn.makefile("rb") as file:
            conn.settimeout(5)
            verb = file.readline().split()[0]
            size = 0
            while (line := file.readline().strip()):
                if line.lower().startswith(b"content-length:"):
                    size = int(line.split(b":")[1])
            body = file.read(size)
            status = "200 OK"
            if verb == b"ANNOUNCE":
                answers.append(body.decode())
                status = "400 Bad Request"
            payload = "\r\n".join(offer) + "\r\n" if verb == b"DESCRIBE" else ""
            conn.sendall((f"RTSP/1.0 {status}\r\nSession: test\r\nTransport: unicast;server_port={udp}\r\n"
                          f"Content-length: {len(payload)}\r\n\r\n{payload}").encode())


def exercise(root, server, service, offer, answers, exe):
    (root / "portable.dat").touch()
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), SDL_VIDEODRIVER="cocoa" if MACOS else "x11",
               SDL_MAC_BACKGROUND_APP="1",
               LIBGL_ALWAYS_SOFTWARE="1", SDL_AUDIODRIVER="dummy", MOONLIGHT_CAPTURE_TIMING="1")
    lib = root / "core-plugins"
    lib.mkdir()
    for slot in ("session-hooks", "client-protocol"):
        (lib / f"{slot}.json").write_text(json.dumps(
            dict(id=f"core.{slot}.test", contract=f"{slot}/1", name="Sample")))
    source = NATIVE / "provider_extensions.c"
    subprocess.run(["cc", *SHARED, "-I", INCLUDE,
                    '-DSLOT="session-hooks"', source, "-o", lib / f"core.session-hooks.test{SUFFIX}"], check=True)
    extension = declarations()

    def configure(ext):
        (lib / "core.client-protocol.test.json").write_text(json.dumps(dict(extensions=ext)))

    configure(extension)

    def run(command, *args, data=b"", ok=True, timeout=25):
        result = subprocess.run([exe, command, f"127.0.0.1:{server.server_port}", *args],
                                env=env, cwd=root, input=data, capture_output=True, timeout=timeout)
        assert (result.returncode == 0) == ok, (command, result.stderr[-240:])
        return result.stdout

    def library():
        info, stamp = {}, None
        for line in run("ui-library-v3").decode().splitlines():
            if line.startswith("fields "):
                info = json.loads(bytes.fromhex(line[7:]))
            if line.startswith("run "):
                stamp = line[4:]
        return info, stamp

    def operation(name, **kwargs):
        data = json.dumps(dict(operation=name, **kwargs)).encode()
        return json.loads(run("ui-operation-v1", HOST, data=data))

    def transfer(name, payload=b"", **kwargs):
        call = json.dumps(dict(operation=name, length=len(payload), **kwargs)).encode()
        result = io.BytesIO(run("ui-transfer-v1", HOST, data=call+b"\n"+payload))
        assert json.loads(result.readline())["status"] == 200
        body = bytearray()
        while True:
            length = result.read(4)
            assert len(length) == 4
            size = int.from_bytes(length, "big")
            if not size:
                assert not result.read()
                return body
            assert size <= 16384
            block = result.read(size)
            assert len(block) == size
            body.extend(block)

    def upload(name, size, **kwargs):
        call = dict(operation=name, write=True, length=size, **kwargs)
        with subprocess.Popen([exe, "ui-transfer-v1", f"127.0.0.1:{server.server_port}", HOST],
                              cwd=root, env=env, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
            proc.stdin.write(json.dumps(call).encode() + b"\n")
            for _ in range(size // len(DATA)):
                proc.stdin.write(DATA)
            proc.stdin.close()
            assert proc.wait(timeout=30) == 0
            assert json.loads(proc.stdout.readline())["status"] == 200
            body = bytearray()
            while True:
                prefix = proc.stdout.read(4)
                assert len(prefix) == 4
                size = int.from_bytes(prefix, "big")
                if size == 0:
                    break
                body.extend(proc.stdout.read(size))
            assert body == b"saved"

    info, stamp = library()
    fields = info["fields"]
    assert fields["VirtualDisplayDriverReady"] == ["0"] and fields["VirtualDisplayHdrCapable"] == ["1"]
    assert fields["Permission"] == ["15"] and fields["UmbraCaps"] == ["0x08"]
    assert fields["ServerCommand"] == [f"C{i}" for i in range(32)]
    server.count = 33
    info, _ = library()
    assert info["overflow"] == ["ServerCommand"] and "ServerCommand" not in info["fields"]
    server.count = 9
    assert stamp and b"{a-b}" in bytes.fromhex(operation("monitors")["body"])
    passed(1, 2)
    reply = operation("save", write=True, path=dict(id="A"), if_match='"1"', body="7b7d")
    assert reply["status"] == 409 and reply["headers"]["X-Hub-Current-Revision"] == "2"
    assert operation("load", path=dict(id="A"), if_none_match='"2"')["status"] == 304
    upload("image-POST", 64*MIB)
    image = transfer("image-GET")
    assert len(image) == 64*MIB
    assert all(image[start:start+len(DATA)] == DATA for start in range(0, len(image), len(DATA)))
    del image
    for size in (512*MIB, 1026*MIB):
        upload("upload", size, headers={"X-Clipboard-Origin": "source"})
    reply = operation("range", path=dict(id="A", index="0"), query=dict(offset="0", length="2"))
    assert reply["headers"] == {"X-Clipboard-SHA256": "0"*64, "X-Clipboard-Offset": "0"}
    assert json.loads(transfer("library", query={"include": "unadded"})) == []
    assert json.loads(bytes.fromhex(operation("diagnostics")["body"]))["sessions"] == [42]
    passed(11, 12, 13, 14)
    for name, value in [
        ("continue-here", {"id": 42}), ("suspend", {"id": 42}), ("add", {"game": "abc"}),
        ("resolution", {"width": 1920, "height": 1080, "fps": 60}),
        ("apply", {"id": 42}), ("undo", {"trial_id": "t1"}), ("record", {"action": "clip"}),
        ("bitrate", {"session": 42, "generation": 7, "kbps": 9000}), ("feedback", {"loss": 0.05}),
    ]:
        reply = operation(name, write=True, body=json.dumps(value).encode().hex())
        assert json.loads(bytes.fromhex(reply["body"]))["trial_id"] == "t1"
        assert server.posts[-1][1] == value
    passed(9, 10, 15, 16, 17, 19)

    def start(resume=True, extra=(), **lifecycle):
        invocation = dict(refresh_millihz=59940, announce={RATE: 59940000}, **lifecycle)
        args = ["42", "--library-host="+HOST, *extra]
        if resume:
            args.append("--resume")
            invocation.update(run=stamp, values=dict(vibeMonitor="{a-b}", clientRefreshRateX100="5994",
                                                     displayRefreshRateMillihertz="59940"))
        output = run("stream", *args, "--invocation="+json.dumps(invocation).encode().hex(), ok=False)
        for line in output.decode().splitlines():
            if line.startswith("ui-fields "):
                return json.loads(bytes.fromhex(line[10:]))["fields"]
        return None

    server.instance = "0"
    assert not library()[1] and not start() and not server.starts
    server.instance = "other"
    assert not start() and not server.starts
    server.instance = "abc7"
    lease = dict(prepare=dict(operation="prepare", write=True, body="7b7d"),
                 release=dict(operation="stop", write=True, body="7b7d"))
    for response in (b'{"ok":false}', b'{"ok":true,"session_id":""}'):
        service.prepared = response
        assert not start(**lease) and not server.starts
    assert [p.split("/")[-1] for p, _ in service.posts] == ["prepare", "prepare"]
    service.prepared = b'{"ok":true,"session_id":"abc"}'
    assert start(**lease) == dict(clientWarning=["display"], clientWarningMessage=["Guest output"])
    assert service.posts[-1][0].endswith("/stop")
    selected = server.starts[-1]
    assert selected["vibeMonitor"] == ["{a-b}"] and selected["hostSessionId"] == ["abc7"]
    assert selected["mode"][0].endswith("x59.940") and selected["clientRefreshRateX100"] == ["5994"]
    assert selected["displayRefreshRateMillihertz"] == ["59940"]
    assert RATE + ":59940000" in answers[-1]
    passed(3, 5, 6, 8)
    for text in ("maxH264Level:31", "adaptiveBitrate:1", "abrMinBitrateKbps:3000",
                 "fecPercentage:-1", "fecSummaryVersion:1", "listMatched:1", "cursorMatched:1"):
        assert text in answers[-1], text
    assert "captureTiming:1" not in answers[-1]
    passed(26)
    # An explicit speaker layout reaches both the launch and native setup.
    offer.append("a=fmtp:97 surround-params=4220123")
    before = len(answers)
    assert start(extra=("--channel-mask=0x33",)) and len(answers) == before + 1
    assert server.starts[-1]["surroundAudioInfo"] == [str((0x33 << 16) | 4)]
    assert "x-nv-audio.surround.numChannels:4" in answers[-1]
    assert "x-nv-audio.surround.channelMask:51" in answers[-1]
    offer.pop()
    before = len(server.starts)
    assert not start(extra=("--channel-mask=0xfff",)) and len(server.starts)==before
    # A second package choice can win the same ID. No clock or FEC answer
    # may survive when the phase offer owns that ID.
    offer.append("a=x-test-phase:1")
    assert start() and "phaseMatched:1" in answers[-1]
    assert "captureTiming:1" not in answers[-1] and "fecSummaryVersion" not in answers[-1]
    offer.pop()
    offer.append("a=x-rl-control:0x5539")
    assert start() and "captureTiming:1" in answers[-1] and "fecSummaryVersion" not in answers[-1]
    assert "listMatched:1" in answers[-1]
    offer[:] = ["v=0", "s=negative"]
    # The launch succeeds but the extended session cannot send ANNOUNCE
    # without v2 control encryption. A later launch must use a fresh offer.
    before = len(answers)
    assert start() and len(answers) == before
    offer.append("a=x-ss-general.encryptionSupported:1")
    assert start() and len(answers) == before + 1
    assert all(k not in answers[-1] for k in
                           ("adaptiveBitrate", "fecSummaryVersion", "listMatched", "cursorMatched"))
    server.app = 0
    server.instance = "0"
    before = len(answers)
    assert not start(False) and len(answers) == before
    server.instance = "issued"
    assert start(False) and server.starts[-1]["appuuid"] == ["abc-42"]
    passed(4, 7)
    for ext in [
        dict(routes=[route("upload", "POST", max_body=MIB+1)]),
        dict(routes=[route("file", request_headers=["Authorization"])]),
        dict(routes=[route("file", timeout_secs=181)]),
        dict(announce=["x-ml-video.captureTiming"]),
        dict(transport=dict(channels=[dict(offer="x-ids", value=1,
                                             messages=[message(7), message(7)])])),
        dict(transport=dict(channels=[dict(offer="x-a", value=1, priority=1, messages=[message(7)]),
                                      dict(offer="x-b", value=1, priority=1, messages=[message(7, variant=1)])])),
        dict(transport=dict(channels=[dict(offer="x-reserved", value=1, priority=255,
                                             messages=[message(0x5502)])])),
    ]:
        configure(ext)
        run("ui-library-v3", ok=False)


def callbacks(root, exe):
    compiler = ["cc", "-std=c11", "-Wall", "-Wextra", "-Werror", "-I", INCLUDE]
    harness = root / "callbacks"
    subprocess.run([*compiler, NATIVE / "sdk_callbacks.c", "-ldl", "-o", harness], check=True)
    lib = root / "core-plugins"
    events = root / "events"
    for slot in ("session-hooks", "audio-output", "controller-source", "desktop-input", "video-filter"):
        module = lib / f"core.{slot}.test{SUFFIX}"
        (lib / f"{slot}.json").write_text(json.dumps(
            dict(id=f"core.{slot}.test", contract=f"{slot}/1", name="Sample")))
        subprocess.run([*compiler, *SHARED, f'-DSLOT="{slot}"',
                        f'-DRESULT="{events}"', NATIVE / "provider_extensions.c",
                        "-o", module], check=True)
        subprocess.run([harness, module], check=True)
        modes = {"video-filter": ["M7_TEST_REDRAW"], "controller-source": ["M7_TEST_NO_BATTERY", "M7_TEST_LEGACY_PAD"],
                 "audio-output": ["M7_TEST_CLOCK_ONLY", "M7_TEST_PULSE_ONLY"]}
        for mode in modes.get(slot, []):
            subprocess.run([harness, module], env=dict(os.environ, **{mode: "1"}), check=True)
    # Also validate the very same artifacts through the shipped module loader.
    (lib / "core.client-protocol.test.json").write_text(json.dumps(dict(extensions=declarations())))
    def check_loader(error=None, **options):
        env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"), **options)
        run = subprocess.run([exe, "plugins", "check-media"],
                             cwd=root, env=env, text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if error:
            assert run.returncode != 0 and error in run.stdout, run.stdout
        else:
            assert run.returncode == 0 and "checked 5 package media providers" in run.stdout, run.stdout

    check_loader()
    check_loader(M7_TEST_REDRAW="1", M7_TEST_PULSE_ONLY="1", M7_TEST_NO_BATTERY="1")
    check_loader(M7_TEST_CLOCK_ONLY="1")
    for slot in ("audio-output", "controller-source", "video-filter"):
        check_loader("unsupported media role version", M7_TEST_STALE=slot)
    check_loader("invalid layer schedule callbacks", M7_TEST_BAD_LAYER="1")
    # Poll the real controller adapter with optional and malformed readings.
    for options in ({}, {"M7_TEST_NO_BATTERY": "1"}, {"M7_TEST_BAD_BATTERY": "1"},
                    {"M7_TEST_BAD_ATTRIBUTES": "1"}):
        run = subprocess.run([exe, "input-status"], cwd=root, text=True,
                             env=dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"), **options),
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        if "M7_TEST_BAD_ATTRIBUTES" in options:
            assert run.returncode > 0 and "invalid device attribute length" in run.stdout, run.stdout
        else:
            assert run.returncode == 0 and "package controller" in run.stdout, run.stdout
    # A capability without its promised entry point must never load.
    subprocess.run([*compiler, *SHARED, '-DSLOT="audio-output"',
                    "-DOMIT_FEEDBACK", NATIVE / "provider_extensions.c",
                    "-o", lib / f"core.audio-output.test{SUFFIX}"], check=True)
    check_loader("missing local feedback callback")
    seen = events.read_text().splitlines()
    assert "invalid" not in seen and seen.count("extra") == 3
    assert set(("connected block totals gap unit decoded received submitted display present "
                "disjoint clock sent variant refused reply motors wave local device reset").split()) <= set(seen)
    assert "datagram" in seen and "totals" in seen
    passed(18, 20, 21)
    assert {"present", "display", "disjoint", "selection", "changed", "received", "variant"} <= set(seen)
    passed(22, 23, 24, 25)
    assert {"extra", "unit", "clock"} <= set(seen)
    passed(27, 28, 29, 30)
    # The desktop and indexed controller checks are assertions in sdk_callbacks.c.
    assert {"motors", "wave", "local", "device", "wide"} <= set(seen)
    passed(31, 32, 33, 34, 35, 36, 37, 38)


def main(backend=None, storage_id=FIXTURE["EXAMPLE"]):
    args = FIXTURE["arguments"](__doc__, backend, storage_id)
    offer = ["v=0", "s=test", "a=x-ss-general.encryptionSupported:1",
             "a=x-ss-general.featureFlags:16777216",
             "a=x-ss-video[0].fecControlVersion:1", "a=x-rl-control:0X5542",
             "a=x-rl-control:0x554c,1", "a=x-ss-video.captureTiming:1"]
    with (tempfile.TemporaryDirectory() as temp, socket.socket() as tcp,
          socket.socket(type=socket.SOCK_DGRAM) as udp,
          HTTPServer(("127.0.0.1", 0), Peer) as server,
          HTTPServer(("127.0.0.1", server.server_port+1), Peer) as service):
        root = Path(temp)
        exe = Path(shutil.copy2(args.backend, root))
        FIXTURE["pair"](root, server, storage_id=args.storage_id)
        service.socket = server.socket.context.wrap_socket(service.socket, server_side=True)
        tcp.bind(("127.0.0.1", 0))
        tcp.listen()
        udp.bind(("127.0.0.1", 0))
        server.port = tcp.getsockname()[1]
        server.count, server.app, server.instance = 32, 42, "abc7"
        server.starts, server.posts, service.posts, answers = [], [], [], []
        threading.Thread(target=rtsp, args=(tcp, udp.getsockname()[1], offer, answers), daemon=True).start()
        for peer in (server, service):
            threading.Thread(target=peer.serve_forever, daemon=True).start()
        try:
            exercise(root, server, service, offer, answers, exe)
            callbacks(root, exe)
            subprocess.run([sys.executable, TESTS / "test-sdk-streams.py",
                            "--backend", args.backend], check=True)
            # The provider suite exercises embedded commands when no custom
            # backend was selected. Keep the same application in every suite.
            selected = ["--external"] if args.standalone else [args.backend]
            subprocess.run([sys.executable, TESTS / "test-stream-providers.py", *selected], check=True)
            assert CASES == set(range(1, 39))
            print("All 38 public SDK cases covered. Post-connect facts and hardware are simulated.")
        finally:
            server.shutdown()
            service.shutdown()


if __name__ == "__main__":
    main()

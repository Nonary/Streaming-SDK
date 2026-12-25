#!/usr/bin/env python3
"""Run the SDK backend against a disposable paired HTTPS peer on loopback."""
import argparse
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import re
import shutil
import ssl
import subprocess
import tempfile
import threading
from urllib.parse import parse_qs, urlsplit


ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = "standalone-client"
HOST = "fixture-host"
OWNER = "core.client-protocol.example"
GUARD = "<PyroshineConditionalCancel>1</PyroshineConditionalCancel>"
PAIRED = "<VibeshinePairedSessionControl>1</VibeshinePairedSessionControl>"
CAP = "<SampleCapability>true</SampleCapability>"
APPS = """<App><ID>42</ID><AppTitle>Play</AppTitle><SteamAppId>0007</SteamAppId>
<PyroshineSource>a</PyroshineSource><Private>hidden</Private>
<PyroshineSource>b</PyroshineSource><ArtVersion>rev-9</ArtVersion>
<IsVr>1</IsVr><VrKind>only</VrKind></App>
<App><ID>43</ID><AppTitle>Other</AppTitle></App>"""


class Peer(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass  # Keep request parameters out of logs.

    def do_PUT(self):
        url = urlsplit(self.path)
        data = self.rfile.read(int(self.headers["Content-Length"]))
        self.server.requests.append((url.path, data, self.headers.get("Content-Range"),
                                     self.headers.get("If-Match"), self.headers.get("Content-Type")))
        self.send_response(409)
        self.send_header("ETag", '"next"')
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_GET(self):
        host = self.server
        url = urlsplit(self.path)
        query = parse_qs(url.query, keep_blank_values=True)
        public = {k: v for k, v in query.items() if k not in {"uniqueid", "uuid"}}
        host.requests.append((url.path, public))
        status = 200
        if url.path == "/fixture/part":
            self.send_response(206 if self.headers.get("Range") == "bytes=2-3" else 400)
            self.send_header("Content-Range", "bytes 2-3/7")
            self.send_header("Content-Length", "2")
            self.end_headers()
            self.wfile.write(b"\0\xff")
            return
        if url.path == "/serverinfo":
            body = (f"<hostname>Test</hostname><uniqueid>{HOST}</uniqueid>"
                    "<state>TEST_SERVER_BUSY</state><currentgame>42</currentgame>"
                    "<appversion>7.1.0.0</appversion><PairStatus>1</PairStatus>"
                    "<ServerCodecModeSupport>1</ServerCodecModeSupport>" + host.flags)
        elif url.path == "/applist":
            body = APPS
        elif url.path == "/cancel":
            body = "<cancel>1</cancel>"
        else:
            status, body = 404, ""
        data = f'<root status_code="{status}">{body}</root>'.encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def arguments(description, backend, storage_id, *, allow_runner=False):
    if not __debug__:
        raise SystemExit("Run this test with Python assertions enabled")
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("--backend", type=Path, default=backend,
                        help="client executable exposing the SDK commands")
    parser.add_argument("--storage-id", default=storage_id,
                        help="application storage ID for the disposable profile (default: %(default)s)")
    if allow_runner:
        parser.add_argument("--runner", type=Path, help="optional cross-target executable wrapper")
    args = parser.parse_args()
    args.standalone = args.backend is None
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "examples/client/target"))
    args.backend = (args.backend or target / "debug" / EXAMPLE).resolve(strict=True)
    return args


def pair(root, server, *, storage_id=EXAMPLE):
    # The directory follows the application ID. The on-disk format is shared.
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]{0,63}", storage_id) or storage_id.endswith("."):
        raise ValueError("invalid application storage ID")

    def openssl(*args):
        return subprocess.check_output(["openssl", *args], cwd=root, stderr=subprocess.PIPE)

    for name in ("peer", "client"):
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1",
                "-subj", f"/CN={name}", "-keyout", f"{name}.key", "-out", f"{name}.pem")
    tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    tls.load_cert_chain(root / "peer.pem", root / "peer.key")
    tls.load_verify_locations(root / "client.pem")
    tls.verify_mode = ssl.CERT_REQUIRED
    server.socket = tls.wrap_socket(server.socket, server_side=True)
    config = root / "config" / storage_id
    config.mkdir(mode=0o700, parents=True)
    profile = config / f"127.0.0.1_{server.server_port}.pair"
    profile.touch(mode=0o600)
    profile.write_text("\n".join([
        "moonlight-7-profile-v1", HOST, str(server.server_port), "0123456789abcdef",
        openssl("x509", "-in", "client.pem", "-outform", "DER").hex(),
        openssl("pkey", "-in", "client.key", "-outform", "DER").hex(),
        openssl("x509", "-in", "peer.pem", "-outform", "DER").hex(),
    ]) + "\n")


def exercise(root, host, backend, *, standalone=False, runner=None):
    player = ([runner.resolve()] if runner else []) + [shutil.copy2(backend, root)]
    (root / "portable.dat").touch()
    env = dict(os.environ, HOME=str(root), XDG_CONFIG_HOME=str(root / "config"),
               XDG_DATA_HOME=str(root / "data"), SDL_VIDEODRIVER="dummy", SDL_AUDIODRIVER="dummy")
    address = f"127.0.0.1:{host.server_port}"
    host.flags = GUARD + CAP

    def run(cmd, *args, ok=True, call=None):
        host.requests = []
        target = [] if cmd == "plugins" else [address]
        proc = subprocess.run([*player, cmd, *target, *args], env=env, cwd=root,
                              timeout=15, capture_output=True, text=True, input=json.dumps(call) if call else None)
        assert (proc.returncode == 0 if ok else proc.returncode > 0), (cmd, proc.stderr)
        return proc.stdout.splitlines()

    def manage(*args):
        reply = json.loads(run("plugins", "manage", *args)[-1])
        assert reply["ok"] and not host.requests
        return reply["state"]

    if standalone:
        # Exercise the example's typed Client API through the built-in provider.
        # Keep the same valid synthetic pairing, changing only its app ID.
        # No authenticated request may leave the client using the sibling record.
        profile = root / "config" / EXAMPLE
        sibling = profile.with_name("org.example.sibling")
        profile.rename(sibling)
        run("library", ok=False)
        assert not host.requests and sibling.is_dir()
        sibling.rename(profile)
        assert run("status") == [f'Paired("{HOST}")']
        assert host.requests == [("/serverinfo", {})]
        assert run("library") == ['"42"\t"Play"', '"43"\t"Other"']
        assert host.requests == [("/serverinfo", {}), ("/applist", {})]
        print("Standalone GameStream status and catalog verified against the paired peer.")

    quit_args = ("42", HOST.encode().hex())
    plain = ["42 1 506c6179", "43 0 4f74686572"]
    assert run("ui-library-v3")[-2:] == plain
    assert host.requests == [("/serverinfo", {}), ("/applist", {})]
    run("ui-quit-session-v1", *quit_args)
    assert host.requests == [("/serverinfo", {}), ("/cancel", {})]

    directory = root / "core-plugins"
    directory.mkdir()

    # Two independent packages use the same catalog operation. No extra
    # serverinfo fields should leak into the launcher when swapping them.
    def select_catalog(name, field, tags):
        owner = f"core.client-protocol.{name}"
        spec = {"query": [{"on": "applist", "field": field, "setting": "include", "omit": False}],
                "app_fields": tags}
        (directory / f"{owner}.json").write_text(json.dumps(spec))
        (directory / "client-protocol.json").write_text(json.dumps({
            "contract": "client-protocol/1", "id": owner, "name": name,
            "settings": [{"key": "include", "kind": "boolean", "label": "Show extras", "default": True}],
        }))

    select_catalog("coop", "umbraCoop", [])
    host.flags = "<UmbraCaps>0</UmbraCaps>"
    coop = run("ui-library-v3")
    assert coop[-2:] == plain and host.requests[-1] == ("/applist", {"umbraCoop": ["1"]})
    host.flags = "<UmbraCaps>4</UmbraCaps>"
    assert run("ui-library-v3") == coop
    assert host.requests[-1] == ("/applist", {"umbraCoop": ["1"]})
    # A different artifact declares its own public metadata and operations.
    host.flags += CAP + "<Entry>Z</Entry><Entry>A</Entry><Run>r1</Run><Hidden>private</Hidden>"
    (directory / "core.client-protocol.coop.json").write_text(json.dumps({
        "extensions": {
            "server_fields": ["UmbraCaps", "Entry"], "repeated": ["Entry"],
            "instance": {"source": "Run", "field": "runId", "echo": "Accepted"},
            "routes": [
                {"operation": "read", "path": "fixture/{id}", "method": "GET", "scope": "paired",
                 "write": False, "max_reply": 2, "query": ["q"], "requires": "SampleCapability"},
                {"operation": "put", "path": "fixture/part", "method": "PUT", "scope": "paired",
                 "write": True, "max_reply": 0, "max_body": 2, "content_type": "application/octet-stream"},
                {"operation": "only-live", "path": "fixture/live", "method": "GET", "scope": "connected",
                 "write": False, "max_reply": 32},
            ]
        }
    }))
    rows = run("ui-library-v3")
    assert rows[2].startswith("fields ") and rows[3].startswith("run ") and len(rows[3]) == 68
    assert json.loads(bytes.fromhex(rows[2][7:])) == {"fields": {"UmbraCaps": ["4"], "Entry": ["Z", "A"]}}
    host.flags += "<UmbraCaps>5</UmbraCaps>"
    assert json.loads(bytes.fromhex(run("ui-library-v3")[2][7:])) == {"fields": {"Entry": ["Z", "A"]}}
    read = {"operation": "read", "path": {"id": "part"}, "range": [2, 3], "query": {"q": "a&b=1"}}
    put = {"operation": "put", "write": True, "body": "00ff", "if_match": '"old"', "content_range": [2, 3, 7]}
    operation = ("ui-operation-v1", HOST.encode().hex())
    result = json.loads(run(*operation, call=read)[0])
    assert result["status"] == 206 and result["range"] == "bytes 2-3/7" and result["body"] == "00ff"
    assert host.requests == [("/serverinfo", {}), ("/fixture/part", {"q": ["a&b=1"]})]
    result = json.loads(run(*operation, call=put)[0])
    assert result["status"] == 409 and result["etag"] == '"next"'
    assert host.requests[-1] == ("/fixture/part", b"\0\xff", "bytes 2-3/7", '"old"', "application/octet-stream")
    for bad in [dict(read, path={"id": ".."}), dict(read, range=[0, 3]), dict(put, write=False),
                dict(put, body="ff"), dict(put, if_match="a\rb"), {"operation": "only-live"}]:
        run(*operation, call=bad, ok=False)
        assert not host.requests
    run("ui-operation-v1", "00", call=read, ok=False)
    assert not host.requests
    host.flags = ""
    run(*operation, call=read, ok=False)
    assert host.requests == [("/serverinfo", {})]

    select_catalog("stereo", "vr", ["IsVr", "VrKind"])
    vr = run("ui-library-v3")[-2:]
    assert host.requests[-1] == ("/applist", {"vr": ["1"]})
    first, metadata = vr[0].rsplit(" ", 1)
    assert first == plain[0] and vr[1] == plain[1]
    assert json.loads(bytes.fromhex(metadata)) == {"fields": {"IsVr": ["1"], "VrKind": ["only"]}}
    (directory / "client-protocol.json").unlink()
    assert run("ui-library-v3")[-2:] == plain
    assert host.requests[-1] == ("/applist", {})

    # The same two packages installed side by side, then a third that needs
    # one of their fields for something else.
    def stack(name, field, tags, **setting):
        owner = f"core.client-protocol.{name}"
        (directory / f"{owner}.json").write_text(json.dumps({
            "query": [{"on": "applist", "field": field, "setting": "include"}], "app_fields": tags}))
        (directory / f"client-protocol.{name}.json").write_text(json.dumps({
            "contract": "client-protocol/1", "id": owner, "name": name,
            "settings": [{"key": "include", "kind": "boolean", "label": "Show extras", "default": True, **setting}]}))
        return owner
    names = {name: stack(name, field, tags) for name, field, tags in
             [("coop", "umbraCoop", []), ("stereo", "vr", ["IsVr", "VrKind"])]}
    assert run("ui-library-v3")[-2:] == vr
    assert host.requests[-1] == ("/applist", {"umbraCoop": ["1"], "vr": ["1"]})
    names["rival"] = stack("rival", "vr", ["IsVr"], default=False)
    # Until the user picks, neither of the two is used. The third is not part
    # of the question.
    question, = manage("state")["choices"]
    assert question["needed"] and {o["id"] for o in question["options"]} == {names["stereo"], names["rival"]}
    assert run("ui-library-v3") and host.requests[-1] == ("/applist", {"umbraCoop": ["1"]})
    for pick, sent in ("stereo", "1"), ("rival", "0"):
        question, = manage("choose", question["claim"], names[pick])["choices"]
        assert not question["needed"]
        fields = json.loads(bytes.fromhex(run("ui-library-v3")[-2].rsplit(" ", 1)[1]))["fields"]
        assert host.requests[-1] == ("/applist", {"umbraCoop": ["1"], "vr": [sent]})
        assert set(fields) == ({"IsVr", "VrKind"} if sent == "1" else {"IsVr"})
    # Back to an open question.
    next(root.rglob("plugin-picks-v1.json")).unlink()
    # A plugin with a guarded quit is never left out quietly.
    guarded = directory / f"{names['stereo']}.json"
    guarded.write_text(json.dumps(dict(json.loads(guarded.read_text()),
                                       cancel={"advertisement": "Ready", "field": "expectedAppId"})))
    run("ui-quit-session-v1", *quit_args, ok=False)
    assert not host.requests
    for name in names:
        (directory / f"client-protocol.{name}.json").unlink()
    host.flags = GUARD + CAP

    # A distributor can copy the example files as-is. With their defaults,
    # the package only exposes catalog data.
    examples = ROOT / "client/examples/providers"
    for name in ("client-protocol.json", f"{OWNER}.json"):
        shutil.copy2(examples / name, directory / name)
    sample = run("ui-library-v3")[-2:]
    assert host.requests == [("/serverinfo", {}), ("/applist", {})]
    page = next(p for p in manage("state")["settings"]["pages"] if p["id"] == OWNER)
    assert page["config"] == {"display": "auto", "vr": False, "fec": 0}
    manage("save-settings", OWNER, page["revision"], '{"vr":true}')
    assert run("ui-library-v3")[-2:] == sample
    assert host.requests[-1] == ("/applist", {"vr": ["1"]})
    page = next(p for p in manage("state")["settings"]["pages"] if p["id"] == OWNER)
    manage("save-settings", OWNER, page["revision"], '{}')

    binding = {"contract": "client-protocol/1", "id": OWNER, "name": "Sample",
               "settings": [{"key": "enabled", "kind": "boolean", "label": "Send hints", "default": True}]}
    (directory / "client-protocol.json").write_text(json.dumps(binding))
    artifact = {
        "query": [{"on": "applist", "field": "vr", "setting": "enabled",
                   "omit": False, "requires": ["SampleCapability"]}],
        "app_fields": ["SteamAppId", "SteamShortcut", "PyroshineSource"],
        "artwork_revision": "ArtVersion",
        "cancel": {"advertisement": "PyroshineConditionalCancel", "field": "expectedAppId"},
    }
    (directory / f"{OWNER}.json").write_text(json.dumps(artifact))
    rows = run("ui-library-v3")[-2:]
    assert host.requests == [("/serverinfo", {}), ("/applist", {"vr": ["1"]})]
    assert rows == sample and rows[1] == plain[1]
    first, metadata = rows[0].rsplit(" ", 1)
    assert first == plain[0]
    assert json.loads(bytes.fromhex(metadata)) == {
        "fields": {"SteamAppId": ["0007"], "PyroshineSource": ["a", "b"]},
        "artworkRevision": "rev-9",
    }
    assert run("ui-library-v2")[-2:] == plain
    for flags in (GUARD, GUARD + CAP + CAP):
        host.flags = flags
        assert run("ui-library-v3")[-2:] == rows
        assert host.requests[-1] == ("/applist", {})
    host.flags = GUARD + CAP
    pages = manage("state")["settings"]["pages"]
    page = next(p for p in pages if p["id"] == OWNER)
    manage("save-settings", OWNER, page["revision"], '{"enabled":false}')
    assert run("ui-library-v3")[-2:] == rows
    assert host.requests[-1] == ("/applist", {})
    # The host withdrew its advertisement after the last successful list.
    for flags in ("", PAIRED, GUARD + GUARD, GUARD.replace(">1<", ">0<")):
        host.flags = flags
        run("ui-quit-session-v1", *quit_args, ok=False)
        assert host.requests == [("/serverinfo", {})]
    host.flags = GUARD
    for stale in (("43", quit_args[1]), ("42", b"other".hex())):
        run("ui-quit-session-v1", *stale, ok=False)
        assert host.requests == [("/serverinfo", {})]
    run("ui-quit-session-v1", *quit_args)
    assert host.requests == [("/serverinfo", {}), ("/cancel", {"expectedAppId": ["42"]})]
    host.flags += PAIRED
    run("ui-quit-session-v1", *quit_args)
    assert host.requests[-1] == ("/cancel", {"pairedSessionApp": ["42"], "expectedAppId": ["42"]})
    for invalid in ("{", '{"cancel":null}', '{"cancel":{"field":"expectedAppId"}}'):
        (directory / f"{OWNER}.json").write_text(invalid)
        run("ui-quit-session-v1", *quit_args, ok=False)
        assert not host.requests


def main(backend=None, storage_id=EXAMPLE):
    args = arguments(__doc__, backend, storage_id, allow_runner=True)
    with tempfile.TemporaryDirectory() as tmp, HTTPServer(("127.0.0.1", 0), Peer) as host:
        pair(Path(tmp), host, storage_id=args.storage_id)
        thread = threading.Thread(target=host.serve_forever, daemon=True)
        thread.start()
        try:
            exercise(Path(tmp), host, args.backend, standalone=args.standalone, runner=args.runner)
        finally:
            host.shutdown()
            thread.join()
    print("Paired library, protocol settings and conditional quit checks passed")


if __name__ == "__main__":
    main()

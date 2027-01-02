"""Host operation lifetimes, signed settings and viewer commands through every peer."""
import json
import os
from pathlib import Path
from struct import pack
from tempfile import TemporaryDirectory
from unittest.mock import patch


def administration(s, root):
    schema = {"title": "Gain", "fields": [
        {"key": "gain", "label": "Gain", "kind": "integer", "default": 1, "min": 1, "max": 4}
    ], "components": [{"kind": "field", "key": "gain"}]}
    entry = dict(schema, id="linked.gain", revision=1, values={"gain": 1})
    s.call("database.driver_dependencies", result=[])
    s.call("register_builtin", {"id": entry["id"], "schema": schema}, None)
    s.call("catalog", result=[entry])
    change = {"id": entry["id"], "revision": 1, "values": {"gain": 3}}
    saved = dict(entry, revision=2, values=change["values"])
    s.call("save", change, saved)
    s.error("save", change, 2, lambda msg: msg.startswith(b"conflict:"))
    s.call("entry", entry["id"], saved)
    s.call("snapshot", entry["id"], {"revision": 2, "values": change["values"]})

    # Public Ed25519 test vector for signed.gain, bound to this exact inert image.
    # Neither the image nor any other local code is launched.
    key, image, signature = [root / name for name in ("fixture.pub", "gain.bin", "gain.sig")]
    key.write_text("-----BEGIN PUBLIC KEY-----\n"
                   "MCowBQYDK2VwAyEA8Gr7xVxZFetB1VLdQAxrKBC7obkrOwslJaGCHPm26JM=\n"
                   "-----END PUBLIC KEY-----\n")
    image.write_bytes(b"manager fixture")
    signature.write_bytes(bytes.fromhex(
        "a55bb2163ea7208a60b7a1bf7b344453c4943e6e972cca252a72db8f74c1f5ec"
        "d493cf321c62226dd4ecea95269669cf83ef45d8731a7ddba20aaedddd70800c"))
    registration = {"id": "signed.gain", "pinned_key": str(key), "executable": str(image),
                    "signature": str(signature), "schema": schema}
    s.error("register_verified", dict(registration, id="signed.other"), 2,
            lambda msg: b"signature" in msg.lower())
    s.call("register_verified", registration, {"revision": 1, "values": {"gain": 1}})
    bundle = root / "bundle.json"
    bundle.write_text(json.dumps({"pinned_key": key.name, "updates": {
        "version": "1.0.0", "directory": "bundles", "repository": "https://example.invalid"}}))
    s.call("installed_bundle", {"id": "signed.gain", "config": str(bundle)}, None)

    # Unmanaged distribution with scheduling disabled. No network activity.
    def inactive(data):
        status = json.loads(data)
        package, = status["packages"]
        return (status["mode"] == "off" and status["revision"] == 0
                and status["busy"] is None and package["installed"] == "3.2.1"
                and package["managed"] is False and package["checked"] is False)

    s.call("updates.status", result=inactive)
    s.call("@share.queue")
    s.call("updates.status", result=inactive)
    s.error("updates.set_mode", {"mode": "off", "revision": 1}, 2,
            lambda msg: msg.startswith(b"conflict:"))
    s.call("updates.set_mode", {"mode": "off", "revision": 0}, inactive)
    s.error("updates.request", {"action": "install", "id": "missing"}, 2,
            lambda msg: msg.startswith(b"conflict:"))
    s.call("updates.tick_at", 1, inactive)
    s.call("updates.tick", result=inactive)
    s.call("updates.notices", result={"available": 0, "busy": False, "failed": False, "restart": False})


def operations(s):
    session = {"seat": 7}
    for name, registration in [("sample", "operation.register"),
                               ("capture", "operation.register_capture"),
                               ("video", "operation.register_video")]:
        generic = name == "sample"
        plugins = [{"id": "alt", "title": "Alternate", "replace": True},
                   {"id": "wrap", "title": "Wrap", "after": True}] if generic else []
        s.call(registration, {"id": name, "title": name.title(), "framed": True,
                              "plugins": plugins}, None)
        provider = "alt" if generic else name
        if generic:
            s.call("set_enabled", {"id": "wrap", "revision": 1, "enabled": True},
                   lambda data: json.loads(data)["values"] == {"enabled": True})
            s.call("operation.select", {"id": name, "revision": 1, "provider": provider},
                   lambda data: json.loads(data)["values"] == {"provider": "alt"})
        initial = {"revision": 0, "values": {}} if generic else None
        s.peer(f"operation.{provider}.open", {"session": session, "snapshot": initial})
        if generic:
            s.peer("operation.wrap.open", {"session": session, "snapshot": {
                "revision": 2, "values": {"enabled": True}}})
        s.call("operation.open", {"id": name, "session": session}, None)
        s.call("operation.last", result=None)
        s.call("operation.status", result={
            "closed": False, "provider": provider, "revision": 2 if generic else 1,
            "decorators": [{"id": "wrap", "revision": 2}] if generic else [],
            "skipped": [], "skipped_details": []})

        if generic:
            # An unbound application item must fail before entering any plugin.
            s.error("operation.call_item", "frame", 1, b"missing resource or wrong kind")
            s.call("operation.last", result=None)
        item = b"" if name == "capture" else b"pixels\0\xff"
        method = "operation.alt.replace" if generic else f"operation.{provider}.owner"
        s.peer(method, item, b"\0")
        s.call("operation.call", item, b"\0")
        s.call("operation.last", result={"decision": {"disposition": "Fulfilled"}, "delivered": False})
        s.peer(method, item, b"\2" + pack("<i", -23))
        s.error("operation.call", item, 2, b"Host operation failed in alt" if generic
                else b"media operation failed; see operation.last")

        def failed(data, expected=provider):
            last = json.loads(data)
            decision = last["decision"]
            return (last["id"] == expected and last["violation"] is None
                    and last["delivered"] is False and last["cause_code"] == -23
                    and decision["disposition"] == {"Changed": "FailOperation"}
                    and decision["explanation"]["operation"] == "operation.call")

        s.call("operation.last", result=failed)
        if generic:
            # An idle decorator after delivery withholds the result.
            s.peer(method, item, b"\1hidden")
            s.peer("operation.wrap.after", b"hidden", b"\0")
            s.call("operation.call", item, b"\0")
            s.call("operation.last", result=lambda data: json.loads(data)["decision"]["disposition"]
                   == {"Changed": "Degrade"})
        s.peer(method, item, b"\1frame\0")
        if generic:
            s.peer("operation.wrap.after", b"frame\0", b"\1edited\0")
        s.call("operation.call", item, b"\1edited\0" if generic else b"\1frame\0")
        s.call("operation.last", result={"decision": {"disposition": "Fulfilled"}, "delivered": True})
        if generic:
            s.peer("operation.wrap.close")
        s.peer(f"operation.{provider}.close")
        s.call("operation.close", result=None)


def viewer(Scenario, root):
    bundle = root / "viewer"
    bundle.mkdir()
    identity = {"id": "org.example.viewer", "version": "1.0.0",
                "private_data": str(root), "bundled_plugins": str(bundle)}
    builtin = {"id": "core.sample", "name": "Example", "contract": "video-filter/1",
               "version": "1.2.3", "settings": [{"key": "amount", "label": "Amount",
               "kind": "integer", "min": 0, "max": 100, "default": 5}]}
    config = dict(identity, kind="client", builtins=[builtin])
    revisions = []

    def page(data, amount):
        envelope = json.loads(data)
        setting, = envelope["state"]["settings"]["pages"]
        revisions.append(setting["revision"])
        return (envelope["ok"] is True and envelope["code"] == "ok"
                and setting["id"] == builtin["id"] and setting["config"] == {"amount": amount})

    s = Scenario("managers", config)
    s.call("identity", result=identity)
    s.call("state", result=lambda data: page(data, 5))
    s.call("managed", False, {"active": [], "filter": None, "pad": None})
    s.call("selected", builtin["contract"], 0)
    s.call("module", ["list", None], lambda data: any(
        m["id"] == builtin["id"] and m["bundled"] == builtin["version"]
        for m in json.loads(data)["modules"]))
    s.call("module_updater", ["status", None], lambda data: any(
        m["id"] == builtin["id"] and m["configured"] is False and m["selected"] == "1.2.3"
        for m in json.loads(data)["modules"]))
    args = ["plugins", "check-media"]
    s.peer("managers.authorize_preflight", {"id": identity["id"], "version": identity["version"],
           "bundled_plugins": str(bundle), "args": args}, False)
    s.error("run_preflight", args, 2, b"host rejected native preflight")
    s.call("run_command", ["unknown"], False)
    s.call("incident", {"level": "warn", "operation": "viewer.test", "message": "Preflight denied",
                        "reason": "Synthetic policy", "outcome": "Provider inactive"}, None)
    s.run(subset=True)

    # Reopen with the actual revision returned by the first process.
    s = Scenario("managers", config)
    save = ["save-settings", builtin["id"], revisions[0], '{"amount":15}']
    s.call("request", save, lambda data: page(data, 15))
    s.error("request", save, 2, lambda msg: msg.startswith(b"stale_settings:"))
    current = {}

    def saved_state(data):
        current.update(json.loads(data))
        return page(data, 15)

    s.call("request", ["state"], saved_state)
    s.run(subset=True)
    assert revisions[0] != revisions[1] == revisions[2]

    # Both CLI routes print one JSON line in addition to the ABI result.
    # Permit either flush order, requiring the exact persisted state in each.
    def strip_cli(output):
        start = output.index(b"{")
        end = output.index(b"\n", start) + 1
        assert start == 0 or end == len(output)
        assert json.loads(output[start:end]) == current
        return output[:start] + output[end:]

    for method, args, result in [("protocol.run", ["state"], None),
                                 ("run_command", ["plugins", "manage", "state"], True)]:
        s = Scenario("managers", config)
        s.call(method, args, result)
        s.run(subset=True, stdout=strip_cli)


def run(Scenario):
    with TemporaryDirectory() as directory, patch.dict(os.environ):
        root = Path(directory).resolve()
        os.environ.pop("STREAMING_MODULES", None)
        os.environ.pop("STREAMING_MODULAR_CLIENT", None)
        s = Scenario("managers", {"kind": "host", "database": str(root / "plugins.db"),
                     "inventory": {"distribution": {"version": "3.2.1"}}})
        administration(s, root)
        operations(s)
        s.run(subset=True)
        viewer(Scenario, root)

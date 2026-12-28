"""Exercise the bundled, signed catalog in a disposable client profile."""
from base64 import b64encode
from hashlib import sha256
import json
from pathlib import Path
from tempfile import TemporaryDirectory


COLLECTION = Path(__file__).resolve().parents[3] / "plugins/assets/plugin-collection"
OFFICIAL = "tsuki:collection"
FILTER = "tsuki.shadow-lift"
PAD = "tsuki.southpaw"


def problem(code):
    return lambda data: data.startswith(code.encode() + b": ")


def artifacts(entry):
    path = COLLECTION / "artifacts" / entry["sha256"]
    payload = path.with_suffix(".m7").read_bytes()
    signature = path.with_suffix(".sig").read_bytes()
    assert sha256(payload).hexdigest() == entry["sha256"]
    return payload, signature


def run(Scenario):
    with TemporaryDirectory(dir=Path.cwd()) as scratch:
        root = Path(scratch).resolve()
        bundle = root / "bundle"
        bundle.mkdir()
        config = dict(id="org.example.signed", version="1.0.0",
                      private_data=str(root), bundled_plugins=str(bundle))
        profile = root / config["id"]
        store = str(profile / "plugins")
        s = Scenario("repository", config)
        s.call("paths", result=config)
        s.call("paths.pairing", result=str(profile))
        s.call("paths.bundled", result=str(bundle))
        s.call("paths.system_launcher", str(bundle / "app"), False)
        s.call("paths.existing", result=None)
        s.call("paths.ensure", result=store)
        s.call("paths.existing", result=store)
        s.call("core", result=[])
        # There are no executable modules in this application package.
        s.call("module_command", ["list", ""], None)
        s.call("slot.begin", result=None)
        descriptor = dict(id="core.demo", name="Demo", contract="video-filter/1", version="1.0.0")
        field = dict(key="enabled", label="Enabled", kind="boolean", default=True)
        s.call("slot.linked", [descriptor, [field]], {"enabled": True})
        s.call("slot.layout", "video-filter/1",
               dict(layout=["video-filter", "core.video-filter", "so"],
                    extra=True, supports=True, sharing="exclusive"))
        s.call("slot.beside", "video-filter/1", None)
        s.call("slot.select", "video-repair/2", None)
        s.call("slot.arrange", "video-filter/1", {"plugins": [], "chain": {}})
        s.call("slot.end", result=None)
        s.call("face.supported", result=True)

        # Use the exact release fixture without creating keys or contacting a publisher.
        index = json.loads((COLLECTION / "index.json").read_bytes())
        public = bytes.fromhex(index["key"])
        fingerprint = sha256(public).hexdigest()
        source = {}

        def official(data):
            source.update(json.loads(data))
            return (source["address"] == OFFICIAL and source["fingerprint"] == fingerprint
                    and source["signature"] == index["signature"]
                    and source["signed_catalog"] == index["catalog"])

        s.call("source.official", result=official)
        s.run(subset=True)

        s = Scenario("repository", config)
        s.call("source.preview", OFFICIAL, source)
        s.call("source.validate", source, None)
        s.call("source.receipt", source, None)
        s.call("source.public_key", source, public)
        s.call("source.trusts_key", [source, index["key"]], True)
        s.error("source.confirm", [OFFICIAL, "0" * 64], 2, problem("key_changed"))
        s.call("source.confirm", [OFFICIAL, fingerprint], source)
        s.call("source.refresh", source, source)
        # A valid receipt from a different address is outside this trust lineage.
        alias = dict(source, address="https://example.invalid/fixture/")
        s.call("source.admits", [source, source], True)
        s.call("source.admits", [source, alias], False)
        # Removing entries from the receipt must invalidate it even with the original signature.
        incomplete = dict(source, catalog=dict(source["catalog"], plugins=[]))
        s.error("source.admits", [source, incomplete], 2, problem("bad_catalog"))
        s.call("preview", OFFICIAL, lambda b: json.loads(b)["fingerprint"] == fingerprint)
        s.error("trust", [OFFICIAL, fingerprint], 2, problem("built_in"))
        s.error("remove", OFFICIAL, 2, problem("built_in"))
        s.call("refresh", OFFICIAL, lambda b: json.loads(b)["installed"] == [])
        entries = {m["id"]: m for m in source["catalog"]["plugins"]}
        s.call("store.issue", entries[FILTER], None)
        s.error("store.verify", FILTER, 2, problem("not_installed"))
        s.error("choose", ["picture.effect", "core.demo"], 2, problem("stale_settings"))
        page = {}

        def installed(data):
            state = json.loads(data)
            page.update(state["settings"]["pages"][0])
            return (state["installed"][0]["id"] == FILTER
                    and state["installed"][0]["enabled"] is False
                    and page["id"] == FILTER and page["config"] == {"strength": 70})

        s.call("install", [OFFICIAL, FILTER], installed)
        s.call("store.verify", FILTER, None)
        s.error("update", FILTER, 2, problem("no_update"))
        s.run(subset=True)

        s = Scenario("repository", config)
        s.call("save", [FILTER, page["revision"], {"strength": 0}],
               lambda b: json.loads(b)["installed"][0]["config"] == {"strength": 0})
        s.error("save", [FILTER, page["revision"], {"strength": 100}], 2, problem("stale_settings"))
        s.call("enable", [FILTER, True], lambda b: json.loads(b)["installed"][0]["enabled"] is True)

        def enabled(data):
            item = json.loads(data)["installed"][FILTER]
            return item["enabled"] is True and item["config"] == {"strength": 0}

        # The first edit would disable the package. An invalid second edit rolls it back.
        disable = dict(action="enable", id=FILTER, enabled=False)
        s.peer("repository.change", enabled, [disable, dict(action="uninstall", id="missing")])
        s.error("store.change", code=2, diagnostic=problem("not_installed"))
        s.call("store.read", result=enabled)
        s.call("selection.resolve", {"managed": True}, lambda b: (
            json.loads(b)["filter"]["eight"] == list(range(256))
            and json.loads(b)["active"][0]["id"] == FILTER))
        s.peer("repository.change", enabled, [disable])
        s.call("store.change", result=None)
        s.call("selection.resolve", {"managed": True}, {"active": [], "filter": None, "pad": None})
        s.call("uninstall", FILTER, lambda b: json.loads(b)["installed"] == [])
        s.run(subset=True)

        s = Scenario("repository", config)
        s.call("state", result=lambda b: json.loads(b)["installed"] == [])
        payload, signature = artifacts(entries[FILTER])
        info = dict(id=FILTER, contract=entries[FILTER]["contract"])
        s.call("artifact.bytes", [OFFICIAL, FILTER, None],
               {"bytes": list(payload), "signature": list(signature)})
        damaged = list(signature)
        damaged[0] ^= 1
        s.error("verify.bytes", [OFFICIAL, list(payload), damaged], 2, problem("bad_signature"))
        s.call("verify.bytes", [OFFICIAL, list(payload), list(signature)], info)
        s.call("artifact", [OFFICIAL, FILTER, 100], info)
        table = payload.split(b"\n", 3)[3]
        s.call("luma8", bytes(range(256)), table[:256])
        s.call("table", False, [*table[:256], *([table[255]] * 768)])
        s.call("luma10", b"".join(i.to_bytes(2, "little") for i in range(1024)), table[256:])
        s.call("release", result=None)
        s.error("luma8", b"\x10", 1, b"no matching verified operation")

        # An explicit local signed face map is independent of managed platform eligibility.
        package = root / "pad"
        package.mkdir()
        key = root / "publisher.pem"
        der = bytes.fromhex("302a300506032b6570032100") + public
        key.write_bytes(b"-----BEGIN PUBLIC KEY-----\n" + b64encode(der) + b"\n-----END PUBLIC KEY-----\n")
        payload, signature = artifacts(entries[PAD])
        (package / "module.m7").write_bytes(payload)
        (package / "module.sig").write_bytes(signature)
        s.call("verify", [str(package), str(key), None], dict(id=PAD, contract=entries[PAD]["contract"]))
        s.call("map", 0x2001, 0x4001)
        s.call("release", result=None)
        s.run(subset=True)

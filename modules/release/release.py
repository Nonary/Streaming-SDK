"""Publish signed core releases from a protected Actions job, or promote existing bytes."""
import argparse
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile
import time

from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey

NAMES = {"pre-release": "Pre-Release", "stable": "Stable"}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def encode(obj):
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()


def sign(key, obj):
    data = encode(obj)
    return dict(manifest=data.decode(), signature=key.sign(data).hex())


def verify(public, envelope):
    data = envelope["manifest"].encode()
    public.verify(bytes.fromhex(envelope["signature"]), data)
    return json.loads(data)


def catalog(pins, channel, snapshot):
    public = Ed25519PublicKey.from_public_bytes(bytes.fromhex(pins["keys"][channel]))
    index = verify(public, json.loads(snapshot))
    require(index["repository"] == pins["repository"] and index["channel"] == channel,
            "wrong repository or channel")
    modules = {}
    for name, item in index["modules"].items():
        meta = verify(public, item)
        require(name == meta["id"] + "--" + meta["target"] and
                re.fullmatch(r"[a-f0-9]{64}", meta["sha256"]), "invalid signed coordinates")
        modules[name] = meta
    return index, modules


def inventory(pins):
    return {entry["id"] + "--" + target: (entry["id"], entry["contract"], target)
            for entry in pins["modules"] for target in entry["targets"]}


def checked(name, data, target):
    require(0 < len(data) <= 128 << 20, "invalid payload size")
    if name == "host.session.seats":
        # Match host-runtime/crates/linux-seat/src/image.rs. Hash and sign
        # the entire framed payload, including the versioned contract.
        header = b"LINUX-SEAT-1\n"
        elf = data[len(header):]
        require(target == "x86_64-unknown-linux-gnu" and data.startswith(header)
                and len(elf) >= 64 and elf.startswith(b"\x7fELF\x02\x01\x01")
                and elf[16:20] in (b"\x02\0\x3e\0", b"\x03\0\x3e\0")
                and any(elf[24:32]), "bad Linux seat worker")
        return
    if name.startswith("client.worker."):
        role = "core." + name.removeprefix("client.worker.")
        header = f"STCORE03\n{role}\n".encode()
        require(data.startswith(header) and len(data) <= 16 << 20, "bad worker role or size")
        data = data[len(header):]
    if name == "client.launcher.ui":
        magic = b"qres"
    elif name == "host.management.console":
        magic = b"WEB01\n"
    elif name == "host.input.devices":
        require(isinstance(json.loads(data), list) and json.loads(data), "empty keyboard map")
        return
    elif "windows" in target:
        magic = b"MZ"
    elif "apple" in target:
        magic = b"\xcf\xfa\xed\xfe"
    else:
        magic = b"\x7fELF"
    require(data.startswith(magic), f"bad {name} payload for {target}")


def assemble(pins, directory, previous, stamp):
    modules, blobs = {}, {}
    expected = inventory(pins)
    paths = {p.stem: p for p in directory.glob("*.bin")}
    # The Qt resource is portable. Bind the same bytes to each supported ABI.
    if "client.launcher.ui--x86_64-unknown-linux-gnu" in paths:
        for name in expected:
            if name.startswith("client.launcher.ui--"):
                paths[name] = paths["client.launcher.ui--x86_64-unknown-linux-gnu"]
    require(paths.keys() == expected.keys(), f"wrong artifacts {paths.keys() ^ expected.keys()}")
    for name, (module, contract, target) in expected.items():
        path = paths[name]
        require(path.is_file() and not path.is_symlink(), "expected regular artifact")
        data = path.read_bytes()
        checked(module, data, target)
        sha = digest(data)
        blobs[sha] = data
        old = previous.get(name, {})
        # Another component changing must not advance a rolled-back module.
        unchanged = old.get("sha256") == sha and old.get("contract") == contract
        version = old["version"] if unchanged else f"{stamp}.0.0"
        modules[name] = dict(id=module, contract=contract, target=target,
                             version=version, sha256=sha, size=len(data))
    return modules, blobs


def gh(*args, data=None):
    return subprocess.run(["gh", *args], input=data, check=True, stdout=subprocess.PIPE).stdout


class GitHub:
    def __init__(self, repo):
        self.repo = repo

    def api(self, path, method="GET", **obj):
        args = ["api", f"repos/{self.repo}/{path}", "-X", method]
        if obj:
            args += ["--input", "-"]
        return json.loads(gh(*args, data=encode(obj) if obj else None) or b"null")

    def pages(self, path):
        result = gh("api", f"repos/{self.repo}/{path}?per_page=100", "--paginate", "--slurp")
        return [entry for page in json.loads(result) for entry in page]

    def read(self, asset):
        require(asset["state"] == "uploaded" and asset["size"] <= 128 << 20, "invalid asset")
        return gh("api", f"repos/{self.repo}/releases/assets/{asset['id']}",
                  "-H", "Accept: application/octet-stream")


class Release:
    def __init__(self, github, channel, releases):
        self.github = github
        self.tag = "modules-" + channel
        self.release = next((r for r in releases if r["tag_name"] == self.tag), None)
        self.assets = {}
        if self.release:
            require(not self.release["draft"] and not self.release.get("immutable"), "unwritable feed")
            self.refresh()

    def refresh(self):
        self.assets = {a["name"]: a for a in self.github.pages(f"releases/{self.release['id']}/assets")}

    def create(self, channel):
        if self.release is None:
            self.release = self.github.api("releases", "POST", tag_name=self.tag,
                target_commitish="main", name="Core modules · " + NAMES[channel],
                prerelease=channel != "stable", make_latest="false",
                body="Signed core modules. The updater verifies the catalog before use.")

    def upload(self, name, data, replace=False):
        require(re.fullmatch(r"[a-z0-9.-]+", name), "invalid asset name")
        if name in self.assets:
            old = self.assets[name]
            if old.get("digest") == "sha256:" + digest(data):
                return
            if not old.get("digest") and old["state"] == "uploaded" and self.github.read(old) == data:
                return
            require(replace or old["state"] == "starter", "immutable asset conflict")
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / name
            path.write_bytes(data)
            args = ["release", "upload", self.tag, str(path), "-R", self.github.repo]
            if name in self.assets:
                args.append("--clobber")
            gh(*args)
        self.refresh()
        asset = self.assets[name]
        require(asset["state"] == "uploaded" and asset["size"] == len(data), "bad upload size")
        if asset.get("digest"):
            require(asset["digest"] == "sha256:" + digest(data), "bad upload digest")
        else:
            require(self.github.read(asset) == data, "bad upload readback")

    def current(self, pins, channel):
        if "latest.json" not in self.assets:
            return {}, {}
        return catalog(pins, channel, self.github.read(self.assets["latest.json"]))


def promote(preview, pins, stamp):
    index, modules = preview.current(pins, "pre-release")
    require(modules and str(index["stamp"]) == stamp, "expected the selected live Pre-Release")
    require(modules.keys() == inventory(pins).keys(), "unexpected Pre-Release inventory")
    blobs = {}
    for name, (module, contract, target) in inventory(pins).items():
        meta = modules[name]
        require((meta["id"], meta["contract"], meta["target"]) == (module, contract, target),
                "unexpected Pre-Release contract")
        sha256 = meta["sha256"]
        if sha256 not in blobs:
            blobs[sha256] = preview.github.read(preview.assets[sha256])
        data = blobs[sha256]
        require(len(data) == meta["size"] and digest(data) == sha256, "Pre-Release digest mismatch")
        checked(module, data, target)
    return index, modules, blobs


def publish(github, pins, action, sha, key, directory, now, requested=""):
    channel = "stable" if action in ("stable", "bootstrap") else "pre-release"
    app = github.repo.removesuffix("-Modules")
    releases = github.pages("releases")
    dest = Release(github, channel, releases)
    old, previous = dest.current(pins, channel)
    old_stamp = old.get("stamp", 0)
    if action == "bootstrap":
        if old:
            return
        stamp, source, modules, blobs = 0, None, {}, {}
    elif action == "pre-release":
        stamp, source = now, sha
        modules, blobs = assemble(pins, directory, previous, stamp)
        if modules == previous:
            print("No module changes. Keeping the live catalog and all versions.")
            return
        require(old.get("source") != sha, "different binaries for the same source revision")
        require(now > old_stamp, "clock moved backwards")
    else:
        require(action == "stable" and requested, "manual promotion needs a Pre-Release ID")
        index, modules, blobs = promote(Release(github, "pre-release", releases), pins, requested)
        stamp, source = index["stamp"], index["source"]
        require(stamp > old_stamp, "Pre-Release is already promoted or older than Stable")
        # A module may have changed and reverted between Stable promotions.
        for name, meta in modules.items():
            prior = previous.get(name, {})
            if prior.get("sha256") == meta["sha256"] and prior["contract"] == meta["contract"]:
                meta["version"] = prior["version"]
        if modules == previous:
            print("Stable already contains these modules.")
            return
    require(source is None if not modules else re.fullmatch(r"[a-f0-9]{40}", source),
            "invalid source commit")
    index = dict(repository=github.repo, channel=channel, source=source, stamp=stamp,
                 modules={name: sign(key, meta) for name, meta in modules.items()})
    signed = encode(sign(key, index))
    require(len(signed) <= 256 * 1024, "catalog exceeds SDK limit")
    require(catalog(pins, channel, signed) == (index, modules), "signing key or catalog mismatch")
    dest.create(channel)
    for name, data in blobs.items():
        dest.upload(name, data)
    dest.upload("latest.json", signed, replace=True)
    when = datetime.fromtimestamp(stamp, timezone.utc).strftime("%Y-%m-%d %H:%M UTC")
    description = (f"Pre-Release `{stamp}` · {when} · [{source[:10]}](https://github.com/{app}/commit/{source})"
                   if source else "Waiting for the first manual Stable promotion.")
    body = (f"{description}\n\nThis feed contains signed core modules for the built-in updater. "
            "Select the channel in the application. It verifies each payload before use.\n\n"
            + "\n".join(f"- `{name}` · {meta['version']}" for name, meta in sorted(modules.items())))
    github.api(f"releases/{dest.release['id']}", "PATCH", body=body, make_latest="false")
    print(f"Published {channel}: {len(modules)} module targets. {description}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["plan", "verify", "bootstrap", *NAMES])
    action = parser.parse_args().action
    raw = os.environ.pop("MODULE_SIGNING_KEY", "")
    pins = json.loads(Path("updates/channels.json").read_text())
    repo = os.environ["GITHUB_REPOSITORY"]
    app = os.environ["APP_REPOSITORY"]
    sha = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    require(pins["repository"] == repo == app + "-Modules" and os.environ["GITHUB_REF"] == "refs/heads/main",
            "release repository or branch mismatch")
    github = GitHub(repo)
    if action in ("plan", "verify"):
        release = Release(github, "pre-release", github.pages("releases"))
        index, previous = release.current(pins, "pre-release")
        if action == "verify":
            rebuilt, _ = assemble(pins, Path("dist"), previous, 0)
            different = sorted(k for k in previous.keys() | rebuilt.keys()
                               if previous.get(k) != rebuilt.get(k))
            require(not different, f"Pre-Release differs for {different}")
            print(f"All {len(rebuilt)} targets match signed Pre-Release {index['stamp']}.")
            return
        stable = Release(github, "stable", github.pages("releases"))
        with open(os.environ["GITHUB_OUTPUT"], "a") as out:
            print("sha=" + sha, file=out)
            print("bootstrap=" + str("latest.json" not in stable.assets).lower(), file=out)
            print("build=" + str(index.get("source") != sha).lower(), file=out)
        return
    if action == "stable":
        require(os.environ["GITHUB_EVENT_NAME"] == "workflow_dispatch", "manual promotion only")
    require(GitHub(app).api("commits/main")["sha"] == sha, "superseded checkout")
    key = Ed25519PrivateKey.from_private_bytes(bytes.fromhex(raw))
    publish(github, pins, action, sha, key, Path("dist"), int(time.time()),
            os.environ.get("PRE_RELEASE_ID", ""))


if __name__ == "__main__":
    main()

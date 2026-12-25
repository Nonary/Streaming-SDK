#!/usr/bin/env python3
"""Publish one stable v3 plugin or host release to a static repository."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def sign(key: Path, message: bytes) -> str:
    # OpenSSL's Ed25519 one-shot operation needs a seekable input.
    with tempfile.TemporaryDirectory() as directory:
        source = Path(directory) / "message"
        source.write_bytes(message)
        signature = subprocess.check_output([
            "openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(key), "-in", str(source)
        ])
    if len(signature) != 64:
        raise ValueError("Expected an Ed25519 signature")
    return signature.hex()


def publish(repo: Path, module: str, target: str, version: str, artifact: Path, key: Path, *, bundle=False):
    if not re.fullmatch(r"[a-z][a-z0-9._-]{0,127}", module):
        raise ValueError("Invalid module ID")
    if not re.fullmatch(r"(?:linux|windows|macos|android)-[a-z0-9_]+", target):
        raise ValueError("Expected a host OS and architecture, e.g. linux-x86_64")
    if len(version) > 64 or not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version) or any(
        int(n) >= 2**64 for n in version.split(".")
    ):
        raise ValueError("Expected a stable major.minor.patch version")
    bundle = bundle or module == "vibeshine-core"
    image = artifact.read_bytes()
    if not 0 < len(image) <= (256 if bundle else 128) * 1024**2:
        raise ValueError("Invalid package size")
    digest = hashlib.sha256(image).hexdigest()
    worker = None if bundle else sign(
        key, f"vibeshine.native-state-worker.v1\n{module}\n".encode() + bytes.fromhex(digest)
    )
    message = f"vibeshine.package.v1\n{module}/{target}\n{version}\n{digest}\n{worker or ''}\n"
    release = dict(version=version, sha256=digest, worker_signature=worker, proof=sign(key, message.encode()))
    directory = repo / module / target
    directory.mkdir(parents=True, exist_ok=True)
    # Never expose a new index before its content-addressed artifact is available.
    with tempfile.TemporaryDirectory(dir=directory) as temp:
        for name, content in [(digest + ".bin", image), ("latest.json", json.dumps(release).encode())]:
            staged = Path(temp) / name
            staged.write_bytes(content)
            os.replace(staged, directory / name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", action="store_true", help="Sign a named host bundle instead of a worker")
    parser.add_argument("repository", type=Path)
    parser.add_argument("module", help="Worker module ID or vibeshine-core for the trusted host")
    parser.add_argument("target", help="For example linux-x86_64 or windows-x86_64")
    parser.add_argument("version")
    parser.add_argument("artifact", type=Path)
    parser.add_argument("key", type=Path, help="Publisher Ed25519 signing key")
    args = parser.parse_args()
    publish(args.repository, args.module, args.target, args.version, args.artifact, args.key, bundle=args.bundle)


if __name__ == "__main__":
    main()

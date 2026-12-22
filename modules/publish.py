"""Sign one module for an operator-pinned static repository using OpenSSL."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile


def publish(directory, key, artifact, module, contract, target, version):
    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
        raise ValueError("expected stable major.minor.patch version")
    data = artifact.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    manifest = json.dumps(dict(id=module, contract=contract, target=target,
                               version=version, size=len(data), sha256=digest),
                          sort_keys=True, separators=(",", ":"))
    directory.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory) as scratch:
        message = Path(scratch) / "manifest"
        message.write_bytes(manifest.encode())
        signature = subprocess.check_output([
            "openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(key), "-in", str(message)
        ])
        if len(signature) != 64:
            raise ValueError("expected an Ed25519 key")
        blob = Path(scratch) / digest
        blob.write_bytes(data)
        os.replace(blob, directory / digest)
        message.write_text(json.dumps(dict(manifest=manifest, signature=signature.hex())))
        os.replace(message, directory / "latest.json")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("directory", "key", "artifact"):
        parser.add_argument(name, type=Path)
    for name in ("module", "contract", "target", "version"):
        parser.add_argument(name)
    publish(**vars(parser.parse_args()))

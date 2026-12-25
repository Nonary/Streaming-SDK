"""Run with python3 tests/signed_updates.py /path/to/libstreaming_host_plugins_c.so."""
import ctypes as c
from contextlib import contextmanager
import json
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import time

PUBLISHER = Path(__file__).resolve().parents[2] / "tools" / "publish_plugin_update.py"
HOST = b"my-host"


def fixture(root):
    key = root / "private.pem"
    public = root / "publisher.pem"
    repo = root / "repo"
    image = root / "test-bundle"
    image.write_bytes(b"local host release for the next launch")
    subprocess.run(["openssl", "genpkey", "-algorithm", "ED25519", "-out", key], check=True)
    subprocess.run(["openssl", "pkey", "-in", key, "-pubout", "-out", public], check=True)
    arch = platform.machine().lower()
    arch = {"amd64": "x86_64", "arm64": "aarch64", "i686": "x86"}.get(arch, arch)
    system = {"Darwin": "macos"}.get(platform.system(), platform.system().lower())
    subprocess.run([
        sys.executable, PUBLISHER, "--bundle", repo, HOST.decode(),
        f"{system}-{arch}", "2.0.0", image, key,
    ], check=True)
    (root / "bundle.json").write_text(json.dumps({
        "pinned_key": public.name,
        "updates": {"version": "1.0.0", "repository": str(repo), "directory": "store"},
    }), encoding="utf-8")
    (root / "inventory.json").write_text(json.dumps({
        "bundles": {HOST.decode(): "bundle.json"},
    }), encoding="utf-8")
    return repo, image.read_bytes()


def verify(library, root):
    sdk = c.CDLL(str(library))
    ptr, text = c.c_void_p, c.c_char_p

    def bind(name, result, *args):
        fn = getattr(sdk, "streaming_host_plugins_" + name)
        fn.argtypes, fn.restype = args, result
        return fn

    create = bind("open", ptr, text)
    destroy = bind("destroy", None, ptr)
    open_queue = bind("updates_open", ptr, ptr, text)
    close_queue = bind("updates_destroy", None, ptr)
    status = bind("updates_status", ptr, ptr)
    request = bind("updates_request", ptr, ptr, text, text)
    set_mode = bind("updates_set_mode", ptr, ptr, c.c_uint64, text)
    tick = bind("updates_tick", ptr, ptr)
    installed = bind("installed_bundle", ptr, text, text)
    free = bind("free", None, ptr)
    code = bind("error_code", text)
    error = bind("error", text)

    def checked(pointer):
        if not pointer:
            raise RuntimeError(code(), error())
        return pointer

    def reply(pointer):
        try:
            return json.loads(c.string_at(checked(pointer)))
        finally:
            free(pointer)

    @contextmanager
    def queue():
        manager = checked(create(str(root / "state.db").encode()))
        try:
            handle = checked(open_queue(manager, str(root / "inventory.json").encode()))
        finally:
            destroy(manager)  # Queue owns its own database reference.
        try:
            yield handle
        finally:
            close_queue(handle)

    def run(handle, action, package=HOST):
        job = reply(request(handle, action, package))
        assert job["busy"] == action.decode() and job["processing"] == HOST.decode(), job
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            job = reply(status(handle))
            if job["busy"] is None:
                entry, = job["packages"]
                assert not job["discoveryFailed"] and entry["error"] is None, job
                return entry
            time.sleep(0.01)
        raise TimeoutError(job)

    repo, expected = fixture(root)
    bundle = str(root / "bundle.json").encode()
    with queue() as handle:
        initial = reply(tick(handle))
        assert initial["mode"] == "off" and initial["busy"] is None
        policy = reply(set_mode(handle, initial["revision"], b"check"))
        assert policy["mode"] == "check" and policy["nextCheck"]
        stale = set_mode(handle, initial["revision"], b"install")
        assert not stale and code() == b"conflict", error()
        offer = run(handle, b"check", None)
        assert offer["installed"] == "1.0.0" and offer["available"] == "2.0.0"
        cached = run(handle, b"download")
        assert cached["downloaded"] and reply(installed(HOST, bundle)) is None

    repo.rename(root / "offline")
    with queue() as handle:
        restored = reply(status(handle))
        assert restored["mode"] == "check" and restored["revision"] == policy["revision"]
        assert restored["packages"][0]["downloaded"]
        result = run(handle, b"install")
        assert result["installed"] == "2.0.0" and result["restartRequired"]

    selected = Path(reply(installed(HOST, bundle)))
    assert selected.read_bytes() == expected
    selected.write_bytes(b"changed after installation")
    rejected = installed(HOST, bundle)
    assert not rejected and code() == b"failed", error()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        verify(Path(sys.argv[1]).resolve(), Path(directory).resolve())
    print("C update queue passed: signed check, offline install, policy conflict and revalidation")

"""Test signed updates against an isolated Linux host, its broker and the actual HTTPS listener."""
import argparse
from contextlib import contextmanager
import hashlib
import http.client
import json
import os
from pathlib import Path
import ssl
import subprocess
import sys
import time


SERVICE = 12001
ACCOUNT = {"user": SERVICE, "group": SERVICE, "extra_groups": []}


def isolate():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("broker", type=Path)
    parser.add_argument("host", type=Path)
    parser.add_argument("--dist", type=Path, help="also publish and compare a built web/dist")
    args = parser.parse_args()
    build = ["--ro-bind", args.dist.resolve(), "/dist"] if args.dist else []
    here = Path(__file__).resolve()
    # Same private state, PID and network isolation as the host portable tests.
    os.execvp("bwrap", [
        "bwrap", "--unshare-pid", "--unshare-net", "--unshare-ipc", "--die-with-parent",
        "--cap-add", "CAP_CHOWN", "--cap-add", "CAP_DAC_OVERRIDE",
        "--cap-add", "CAP_SETUID", "--cap-add", "CAP_SETGID", "--tmpfs", "/",
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
        "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
        "--dev", "/dev", "--proc", "/proc", "--dir", "/var/lib", "--dir", "/run",
        "--perms", "01777", "--dir", "/tmp", "--dir", "/web",
        "--ro-bind", args.broker.resolve(), "/broker", "--ro-bind", args.host.resolve(), "/core",
        "--ro-bind", here, "/test.py", "--ro-bind", here.parent / "pack.py", "/pack.py",
        "--ro-bind", here.parents[1] / "publish.py", "/publish.py", "--chdir", "/",
        *build, "--clearenv", "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/tmp",
        "--setenv", "STREAMING_WEB_DIR", "/web", "--setenv", "STREAMING_MODULES", "/state/pins.json",
        "/usr/bin/python3", "-B", "/test.py",
    ])


def wait(proc, ready):
    for _ in range(400):
        if proc.poll() is not None:
            raise RuntimeError(f"{proc.args[0]} stopped early: {proc.returncode}")
        if ready():
            return
        time.sleep(.05)
    raise TimeoutError(proc.args[0])


def probing(pid):
    # The host publishes its listener before background codec probes finish.
    # As in the portable provider test, let the native runtime settle before shutdown.
    for task in Path(f"/proc/{pid}/task").glob("*/comm"):
        try:
            if task.read_text().startswith(("standard-codec", "pyrowave-offer")):
                return True
        except FileNotFoundError:
            pass
    return False


class Console:
    route = "/api/core-updates"

    codes = []  # one isolated profile across service restarts

    def __init__(self, address, context):
        self.address = address
        self.context = context
        self.cookie = ""
        self.csrf = ""

    def request(self, path, status=200, *, post=None, approval=None):
        conn = http.client.HTTPSConnection(*self.address, context=self.context, timeout=5)
        try:
            headers = {"Cookie": self.cookie, "X-CSRF-Token": self.csrf}
            if approval:
                headers["X-Owner-Challenge"] = approval["challenge"]
                headers["X-Owner-Code"] = self.codes.pop()
            if post is None:
                conn.request("GET", path, headers=headers)
            else:
                headers["Content-Type"] = "application/json"
                conn.request("POST", path, json.dumps(post), headers)
            response = conn.getresponse()
            assert response.status == status, (path, response.status)
            if cookie := response.getheader("Set-Cookie"):
                self.cookie = cookie.split(";")[0]
            return response.read()
        finally:
            conn.close()

    def login(self):
        self.request(self.route, 401)
        password = "integration-test-password"
        if not json.loads(self.request("/api/auth/status"))["credentials_configured"]:
            self.csrf = json.loads(self.request("/api/csrf-token"))["csrf_token"]
            setup = self.request("/api/password", post={"newUsername": "operator", "newPassword": password,
                                            "confirmNewPassword": password})
            self.codes.extend(json.loads(setup)["ownerCodes"])
        self.csrf = json.loads(self.request("/api/csrf-token"))["csrf_token"]
        self.request("/api/auth/login", post={"username": "operator", "password": password})
        self.csrf = json.loads(self.request("/api/csrf-token"))["csrf_token"]

    def updates(self, **command):
        if command:
            approval = None
            if command["action"] != "check":
                approval = json.loads(self.request(self.route, 428, post=command))
                assert approval["offline"] and self.codes
            assert json.loads(self.request(self.route, post=command, approval=approval))["busy"]
        for _ in range(200):
            result = json.loads(self.request(self.route))
            if not result["busy"] and result["report"] is not None:
                assert not result["error"], result
                report = result["report"]
                assert "/tmp" not in json.dumps(report) and "/state/pins.json" not in json.dumps(report)
                entry, = (m for m in report["modules"] if m["id"] == "host.management.console")
                assert entry["configured"]
                return report, entry
            time.sleep(.05)
        raise TimeoutError("core update report")


@contextmanager
def serve():
    log = Path("/tmp/host.log")
    args = ["/core", "serve", "/tmp/profile.sqlite", "--init-port", "49500"]
    with log.open("w") as out, subprocess.Popen(args, stderr=out, **ACCOUNT) as proc:
        try:
            wait(proc, lambda: "Web console https://127.0.0.1:49501/" in log.read_text()
                 and not probing(proc.pid))
            # Trust only the disposable host's certificate on the private loopback network.
            address = ("127.0.0.1", 49501)
            cert = ssl.get_server_certificate(address, timeout=5)
            context = ssl.create_default_context(cadata=cert)
            context.check_hostname = False

            yield Console(address, context)
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=20)
                except subprocess.TimeoutExpired:
                    proc.kill()
            if proc.returncode != 0:
                print(log.read_text(), file=sys.stderr)
    assert proc.returncode == 0


def exercise():
    from pack import pack
    from publish import publish

    os.umask(0o022)
    Path("/state").mkdir(mode=0o700)
    os.chown("/state", SERVICE, SERVICE)
    key = Path("/tmp/publisher.pem")
    subprocess.run(["openssl", "genpkey", "-algorithm", "Ed25519", "-out", key], check=True)
    der = subprocess.check_output(["openssl", "pkey", "-in", key, "-pubout", "-outform", "der"])
    name = "host.management.console"
    feed = Path("/tmp/repository")
    Path("/state/pins.json").write_text(json.dumps({name: {"key": der[-32:].hex(), "repository": str(feed)}}))
    Path("/web/index.html").write_bytes(b"bundled")
    Path("/web/original.js").write_bytes(b"original")
    dist = Path("/tmp/dist")
    (dist / "assets").mkdir(parents=True)
    (dist / "index.html").write_text('<script src="/assets/ui.js"></script>')
    archive = Path("/tmp/ui.web")

    def command(action, ok=True):
        p = subprocess.run(["/core", "modules", action, name], capture_output=True, timeout=15, **ACCOUNT)
        assert p.returncode >= 0 and (p.returncode == 0) == ok, (action, p.stdout, p.stderr)
        return p.stdout

    def offer(version, contract="web-console/1", truncate=False):
        (dist / "assets/ui.js").write_text(version)
        blob = pack(dist)
        if truncate:
            blob.pop()
        archive.write_bytes(blob)
        publish(feed, key, archive, name, contract, "any", version)
        return hashlib.sha256(blob).hexdigest()

    assert b"host.management.console\tweb-console/1\tany\t0.1.0" in subprocess.check_output(["/core", "modules", "list"], **ACCOUNT)
    offer("0.1.1")
    assert b"available" in command("check")
    with serve() as console:
        assert console.request("/") == b"bundled"
        console.login()
        report, entry = console.updates()
        assert report["mode"] == "off" and entry["selected"] == "0.1.0"
        _, entry = console.updates(action="check")
        assert entry["available"] == "0.1.1"
        assert json.loads(console.request("/api/metadata"))["coreUpdates"] == 1
        _, entry = console.updates(action="update", id=name)
        assert entry["selected"] == "0.1.1" and entry["can_rollback"] and entry["changed"]
        assert console.request("/") == b"bundled"
    with serve() as console:
        assert console.request("/settings") == (dist / "index.html").read_bytes()
        assert console.request("/assets/ui.js") == b"0.1.1"
        console.request("/original.js", 404)
        assert not json.loads(console.request("/api/auth/status"))["authenticated"]
        console.login()
        console.updates()
        offer("0.1.2", "web-console/2")
        command("update", False)
        _, entry = console.updates(action="update")
        assert entry["error"] and not entry["changed"] and entry["selected"] == "0.1.1"
        assert json.loads(console.request("/api/metadata"))["coreUpdateIssue"]
        offer("0.1.2", truncate=True)
        command("update", False)
        assert b"0.1.1" in command("status")
        digest = offer("0.1.2")
        report, _ = console.updates(action="policy", mode="install")
        assert report["mode"] == "install"
        assert console.request("/assets/ui.js") == b"0.1.1"
    # A persisted automatic policy runs as soon as the service starts. The
    # listener that was already opened retains its original asset snapshot.
    with serve() as console:
        console.login()
        report, entry = console.updates()
        assert entry["selected"] == "0.1.2"
        assert report["next_check"] - report["last_check"] == 6 * 60 * 60
        assert not json.loads(console.request("/api/metadata"))["coreUpdateIssue"]
        assert console.request("/assets/ui.js") == b"0.1.1"
        report, _ = console.updates(action="policy", mode="off")
        assert report["next_check"] is None
    with serve() as console:
        assert console.request("/assets/ui.js") == b"0.1.2"
        path, = Path("/state/pins.installed/host.management.console/any").glob(digest + ".*")
        path.write_bytes(b"corrupt")
        assert console.request("/assets/ui.js") == b"0.1.2"
    with serve() as console:
        assert console.request("/") == b"bundled"
        console.login()
        report, _ = console.updates()
        assert report["mode"] == "off"
        _, entry = console.updates(action="rollback", id=name)
        assert entry["selected"] == "0.1.1"
        assert console.request("/") == b"bundled"
    with serve() as console:
        assert console.request("/assets/ui.js") == b"0.1.1"
    command("rollback")
    with serve() as console:
        assert console.request("/") == b"bundled"
    print("PASS operator HTTPS check, update, scheduled install after restart and rollback")
    build = Path("/dist")
    if build.is_dir():
        archive.write_bytes(pack(build))
        publish(feed, key, archive, name, "web-console/1", "any", "0.1.3")
        command("update")
        total = 0
        with serve() as console:
            for file in build.rglob("*"):
                # The web service excludes license text from the static MIME allowlist.
                if file.is_file() and file.suffix != ".txt":
                    path = "/" + file.relative_to(build).as_posix()
                    assert console.request(path) == file.read_bytes(), path
                    total += 1
        print(f"PASS host.management.console served {total} production assets byte-for-byte")
    print("PASS host.management.console signed HTTPS selection, compatibility, isolation, tamper fallback and rollback")


if __name__ == "__main__":
    if Path(__file__) != Path("/test.py"):
        isolate()
    with subprocess.Popen(["/broker", "protect-core", str(SERVICE)]) as broker:
        try:
            wait(broker, Path("/run/vibeshine-protected/core.sock").is_socket)
            exercise()
        finally:
            broker.terminate()

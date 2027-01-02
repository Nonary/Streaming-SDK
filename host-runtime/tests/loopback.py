"""Exercise fresh identity, immediate shutdown and restart on Linux loopback."""
import argparse
from contextlib import ExitStack
from http.client import HTTPConnection
import json
import os
import pwd
from pathlib import Path
import re
import select
import socket
import subprocess
import tempfile
import time
import xml.etree.ElementTree as ET


def launch(binary, root, port, expected, assets, portable=False):
    # No inherited module configuration, launcher variables or user data.
    env = dict(PATH=os.environ["PATH"], HOME=str(root), XDG_STATE_HOME=str(root),
               STREAMING_WEB_DIR=str(assets or root))
    profile = ["--portable", root / "profile"] if portable else [root / "host.db"]
    args = [binary, "serve", *profile, "--init-port", str(port)]
    log = root / "startup.log"
    with log.open("wb") as diagnostics, subprocess.Popen(
            args, env=env, cwd=root, stderr=diagnostics) as service:
        try:
            deadline = time.monotonic() + 15
            while service.poll() is None and time.monotonic() < deadline:
                # A busy base port may have triggered fallback. Contact only
                # the listener that this process just announced.
                match = re.search(rb"Moonlight HTTP 127\.0\.0\.1:(\d+) and HTTPS", log.read_bytes())
                if match:
                    break
                time.sleep(0.025)
            else:
                raise RuntimeError(f"host did not announce a loopback listener\n{log.read_text()[-1024:]}")
            connection = HTTPConnection("127.0.0.1", int(match[1]), timeout=5)
            try:
                connection.request("GET", "/serverinfo")
                response = connection.getresponse()
                info = ET.fromstring(response.read())
                if response.status != 200 or info.findtext("hostname") != expected:
                    raise RuntimeError("unexpected discovery response or application name")
                return info.findtext("uniqueid")
            finally:
                connection.close()
        finally:
            # Codec discovery may still be in progress at this point.
            if service.poll() is None:
                service.terminate()
            try:
                status = service.wait(timeout=12)
            except subprocess.TimeoutExpired:
                service.kill()
                raise
            if status:
                raise RuntimeError(f"host exited with status {status}")


def mapped_sandbox(args):
    # Let the distro sandbox create the namespace. Supply only two IDs,
    # using the invoking user's own subordinate ranges. No host root,
    # elevated test harness or change to runner namespace policy is needed.
    account = pwd.getpwuid(os.getuid()).pw_name

    def subordinate(path):
        for line in Path(path).read_text().splitlines():
            owner, first, count = line.split(":")
            if owner in (account, str(os.getuid())) and int(first) > 0 and int(count) > 0:
                return int(first)
        raise RuntimeError(f"{account} needs a subordinate ID in {path}")

    uid, gid = subordinate("/etc/subuid"), subordinate("/etc/subgid")
    with ExitStack() as resources:
        def pipe():
            reader, writer = os.pipe()
            return (resources.enter_context(os.fdopen(reader, "rb")),
                    resources.enter_context(os.fdopen(writer, "wb")))

        info, report = pipe()
        wait, ready = pipe()
        command = ["bwrap", "--unshare-user", "--uid", "0", "--gid", "0",
                   "--info-fd", str(report.fileno()), "--userns-block-fd", str(wait.fileno()), *args]
        with subprocess.Popen(command, pass_fds=(report.fileno(), wait.fileno())) as sandbox:
            report.close()
            wait.close()
            try:
                if not select.select([info], [], [], 10)[0]:
                    raise TimeoutError("bubblewrap did not report its user namespace")
                child = str(int(json.load(info)["child-pid"]))
                for helper, own, other in [("newuidmap", os.getuid(), uid), ("newgidmap", os.getgid(), gid)]:
                    subprocess.run([helper, child, "0", str(own), "1", "12001", str(other), "1"],
                                   check=True, timeout=5)
                ready.write(b"1")
                ready.close()
                if sandbox.wait(timeout=75):
                    raise subprocess.CalledProcessError(sandbox.returncode, command)
            finally:
                if sandbox.poll() is None:
                    sandbox.kill()


def isolated(binary, broker, name, assets):
    """Use the production storage broker inside a disposable user namespace.

    Namespace root maps to the unprivileged caller and runs only the broker.
    The host uses a separate subordinate UID with no capabilities. There is no
    mounted home, system broker socket, external network or writable host data.
    """
    if os.geteuid() == 0:
        raise RuntimeError("run the namespace fixture from an unprivileged account")
    args = ["--die-with-parent", "--unshare-pid", "--unshare-net",
            "--unshare-ipc", "--unshare-uts", "--unshare-cgroup-try",
            "--cap-add", "CAP_CHOWN", "--cap-add", "CAP_DAC_OVERRIDE",
            "--cap-add", "CAP_SETUID", "--cap-add", "CAP_SETGID",
            "--new-session", "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
            "--setenv", "HOME", "/tmp", "--ro-bind", "/usr", "/usr",
            "--symlink", "usr/bin", "/bin", "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib64" if Path("/usr/lib64").exists() else "usr/lib", "/lib64",
            "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/run", "--tmpfs", "/var",
            "--dir", "/var/lib", "--perms", "01777", "--tmpfs", "/tmp", "--chdir", "/tmp",
            "--ro-bind", binary, "/host", "--ro-bind", broker, "/broker",
            "--ro-bind", Path(__file__).resolve(), "/loopback.py"]
    if assets:
        args += ["--ro-bind", assets, "/web"]
    # Keep both children inside the PID namespace. A short-lived peer may
    # exit before serving the first request, which should fail this check.
    args += ["--", "/bin/bash", "-ec", """
        /broker protect-core 12001 &
        broker=$!
        trap 'kill "$broker" 2>/dev/null || :' EXIT
        for i in {1..100}; do
            test -S /run/vibeshine-protected/core.sock && break
            kill -0 "$broker"
            sleep .05
        done
        test -S /run/vibeshine-protected/core.sock
        setpriv --reuid=12001 --regid=12001 --clear-groups --no-new-privs python3 -I -B /loopback.py /host "$@"
        """, "fixture", name]
    if assets:
        args += ["--assets", "/web"]
    mapped_sandbox(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("name")
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--portable", action="store_true", help="use a private profile without a broker")
    modes.add_argument("--broker", type=Path, help="start the state broker in a disposable Linux namespace")
    parser.add_argument("--assets", type=Path, help="use the packaged console instead of placeholder HTML")
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    assets = args.assets.resolve(strict=True) if args.assets else None
    if args.broker:
        return isolated(binary, args.broker.resolve(strict=True), args.name, assets)
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        (root / "index.html").write_text("<title>Host fixture</title>")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        identity = launch(binary, root, port, args.name, assets, args.portable)
        if not identity or launch(binary, root, port, args.name, assets, args.portable) != identity:
            raise RuntimeError("host identity changed across restart")
    print(f"{args.name} retained its identity and stopped cleanly after both launches")


if __name__ == "__main__":
    main()

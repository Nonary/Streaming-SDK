"""Exercise paired H.264 over the wire inside the test's isolated namespace."""

import array
import contextlib
import hashlib
import http.client
import json
import math
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import ssl
import subprocess
import sys
import time
from xml.etree import ElementTree

from Xlib import X, display, error

WORK = Path("/work")
CLIENT = "/test/client"
STORAGE_ID = os.environ["STREAMING_TEST_CLIENT_ID"]
CLIENT_NAME = os.environ["STREAMING_TEST_CLIENT_NAME"]
ENDPOINT = "127.0.0.1:47989"
HOST_NAME = "Isolated-M7-Source"
MARKERS = (0xDD2020, 0x20DD20, 0x2020DD)
OVERLAY = 0xF020F0
SAMPLE_X = 90
SAMPLE_Y = 90


def check(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait_for(description, seconds, try_once):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        result = try_once()
        if result is not None:
            return result
        time.sleep(0.025)
    raise RuntimeError(f"Timed out waiting for {description}")


def stop_process(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=2)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=2)


def start(stack, args, env, log):
    if "MOONLIGHT_TEST_RENDER_NODE" in os.environ and args[0] != "/test/vaapi-tests":
        # Non-decoder children share our isolated loopback and X11 sockets,
        # but their mount/PID view exposes neither the node nor our /proc roots.
        args = ["bwrap", "--die-with-parent", "--unshare-pid", "--bind", "/", "/",
                "--proc", "/proc", "--tmpfs", "/dev/dri", "--tmpfs", "/sys", "--", "/usr/bin/sh", "-c",
                'test ! -e "$MOONLIGHT_TEST_RENDER_NODE" && test ! -e /sys/class/drm || exit 95; exec "$@"',
                "no-render-device", *args]

    output = stack.enter_context(log.open("wb"))
    proc = subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL, stdout=output,
                            stderr=subprocess.STDOUT)
    stack.callback(stop_process, proc)
    return proc


def isolated():
    check("HOME" not in os.environ and not Path("/home").exists(),
          "Test must run without the real home directory or environment")
    links = subprocess.check_output(["ip", "-brief", "addr"], text=True, timeout=3)
    interfaces = [line.split()[0] for line in links.splitlines() if line]
    check(interfaces == ["lo"], "Test requires a private loopback-only network namespace")
    check(not any(Path(path).exists() for path in ("/dev/input", "/dev/uinput", "/run/user")),
          "Unexpected physical input or host session path in sandbox")
    if node := os.environ.get("MOONLIGHT_TEST_RENDER_NODE"):
        check(Path(node).is_char_device() and list(Path("/dev/dri").iterdir()) == [Path(node)],
              "Expected precisely one scoped Intel render device")
    else:
        check(not Path("/dev/dri").exists() and not Path("/sys/class/drm").exists(),
              "Unexpected graphics device or metadata in sandbox")


def virtual_display(stack, label, number):
    directory = WORK / label
    directory.mkdir(mode=0o700)
    authority = directory / "Xauthority"
    authority.touch(mode=0o600)
    address = f":{number}"
    env = dict(os.environ, DISPLAY=address, XAUTHORITY=str(authority),
               XDG_SESSION_TYPE="x11", SDL_VIDEODRIVER="x11", LIBGL_ALWAYS_SOFTWARE="1")
    for kind in ("CONFIG", "CACHE", "DATA", "STATE", "RUNTIME"):
        path = directory / kind.lower()
        path.mkdir(mode=0o700)
        env[f"XDG_{kind}_HOME" if kind != "RUNTIME" else "XDG_RUNTIME_DIR"] = str(path)
    subprocess.run(
        ["xauth", "-q", "-f", authority, "source", "-"],
        input=f"add {address} MIT-MAGIC-COOKIE-1 {secrets.token_hex(16)}\n",
        env=env, text=True, check=True, timeout=3, capture_output=True,
    )
    xserver = start(
        stack,
        ["Xvnc", address, "-auth", authority, "-rfbport", "-1",
         "-rfbunixpath", directory / "rfb.sock", "-rfbunixmode", "384",
         "-nolisten", "tcp", "-extension", "GLX", "-geometry", "1280x720",
         "-depth", "24", "-noreset"],
        env, directory / "xserver.log",
    )

    def ready():
        check(xserver.poll() is None, f"{label} X server exited early")
        status = subprocess.run(["xdpyinfo"], env=env, timeout=2, stdout=subprocess.DEVNULL,
                                stderr=subprocess.DEVNULL).returncode
        return True if status == 0 else None

    wait_for(f"{label} X11", 6, ready)
    # Python-Xlib reads XAUTHORITY from process environment when connecting.
    os.environ["XAUTHORITY"] = str(authority)
    conn = display.Display(address)
    stack.callback(conn.close)
    return env, conn


def host_configuration(audio=False, retained=False):
    config = WORK / "sunshine.conf"
    apps = WORK / "apps.json"
    app = {"name": "Desktop"}
    if retained:
        app = {"name": "Retained fixture", "cmd": "/usr/bin/sleep 73.51"}
    apps.write_text(json.dumps({"env": {}, "apps": [app]}))
    config.write_text(
        "capture = x11\n"
        "encoder = software\n"
        "bind_address = 127.0.0.1\n"
        "upnp = disabled\n"
        f"sunshine_name = {HOST_NAME}\n"
        "keyboard = disabled\n"
        "mouse = disabled\n"
        "controller = disabled\n"
        f"file_apps = {apps}\n"
        f"pkey = {WORK / 'host-key.pem'}\n"
        f"cert = {WORK / 'host-cert.pem'}\n"
        f"file_state = {WORK / 'test-host.json'}\n"
        f"log_path = {WORK / 'host.log'}\n"
        "update_check_interval = 0\n"
        "system_tray = disabled\n"
        + ("audio_sink = moonlight_source\nvirtual_sink = moonlight_source\n" if audio else "")
    )
    return config


def server_info(host):
    check(host.poll() is None, "Isolated host exited before advertising serverinfo")
    try:
        with contextlib.closing(http.client.HTTPConnection("127.0.0.1", 47989, timeout=.4)) as conn:
            conn.request("GET", "/serverinfo")
            response = conn.getresponse()
            if response.status == 200:
                return ElementTree.fromstring(response.read(65536))
    except (OSError, http.client.HTTPException):
        pass
    return None


def admin_post(trust, fingerprint, path, body, token=None):
    with contextlib.closing(
        http.client.HTTPSConnection("127.0.0.1", 47990, context=trust, timeout=4)
    ) as conn:
        conn.connect()
        observed = hashlib.sha256(conn.sock.getpeercert(binary_form=True)).hexdigest()
        check(observed == fingerprint, "Unexpected ephemeral admin certificate")
        headers = {"Content-Type": "application/json"}
        if token:
            headers["Authorization"] = f"Session {token}"
        conn.request("POST", path, json.dumps(body), headers)
        response = conn.getresponse()
        check(response.status == 200, f"Admin {path} returned HTTP {response.status}")
        return json.loads(response.read(8192))


def pair(stack, host, client_env, observer_env=None):
    info = wait_for("isolated host serverinfo", 12, lambda: server_info(host))
    host_id = info.findtext("uniqueid")
    check(info.findtext("hostname") == HOST_NAME and host_id, "Unexpected fixture host identity")
    cert = WORK / "host-cert.pem"
    fingerprint = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert.read_text())).hexdigest()
    trust = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    trust.check_hostname = False
    trust.load_verify_locations(cafile=str(cert))
    password = secrets.token_urlsafe(24)
    admin_post(trust, fingerprint, "/api/password", {
        "currentUsername": "", "currentPassword": "", "newUsername": "fixture",
        "newPassword": password, "confirmNewPassword": password,
    })
    token = admin_post(trust, fingerprint, "/api/auth/login",
                       {"username": "fixture", "password": password})["token"]
    def pair_client(client_env, label, *identity_args):
        private_log = WORK / f"client-pair-{label}.log"
        client = start(stack, [CLIENT, "pair", ENDPOINT, *identity_args], client_env, private_log)

        def get_prompt():
            check(client.poll() is None, "Client exited before displaying the pairing PIN")
            return re.search(r"PIN (\d{4})", private_log.read_text()[:4096])

        prompt = wait_for("ordinary pairing PIN", 6, get_prompt)
        time.sleep(.30)  # Allow the loopback getservercert request to enter the host's PIN wait.
        admin_post(trust, fingerprint, "/api/pin", {"pin": prompt[1], "name": f"Isolated M7 {label}"}, token)
        check(client.wait(timeout=8) == 0, "Ordinary client pairing failed")
        pairing_files = list((Path(client_env["XDG_CONFIG_HOME"]) / STORAGE_ID).glob("*.pair"))
        check(len(pairing_files) == 1 and pairing_files[0].stat().st_mode & 0o777 == 0o600,
              "Expected one private fixture client pairing")
        listing = subprocess.check_output([CLIENT, "list", ENDPOINT], text=True,
                                          env=client_env, timeout=5)
        title = "Retained fixture" if observer_env else "Desktop"
        match = re.search(r'^(\d+)\s+"' + re.escape(title) + r'"$', listing, re.MULTILINE)
        check(match, f"Pinned client app list did not include {title}")
        with pairing_files[0].open() as profile:
            _, saved_host, _, identity, _, _, pinned_cert = profile.read().splitlines()
        check(saved_host == host_id and hashlib.sha256(bytes.fromhex(pinned_cert)).hexdigest() == fingerprint,
              "Client did not pin the fixture host identity and certificate")
        return match[1], identity

    app_id, identity = pair_client(client_env, "launcher")
    if observer_env:
        observed_app, observed_identity = pair_client(observer_env, "observer", host_id, fingerprint)
        check(observed_app == app_id and observed_identity != identity,
              "Expected two independent paired identities and the same app catalog ID")
    print("[pair] Ordinary PIN, pinned TLS, private profile and app list passed")
    return app_id

def unresponsive_display(stack, viewer_env, number, command, interrupt):
    address = f":{number}"
    path = Path(f"/tmp/.X11-unix/X{number}")
    log = WORK / f"stalled-display-{number}.log"
    env = dict(viewer_env, DISPLAY=address)
    with socket.socket(socket.AF_UNIX) as stub:
        stub.bind(str(path))
        try:
            stub.listen(1)
            stub.settimeout(3)
            started = time.monotonic()
            client = start(stack, [CLIENT, *command], env, log)
            peer, _ = stub.accept()
            with peer:
                peer.settimeout(2)
                check(bool(peer.recv(1024)), "Client did not begin a real X11 handshake")
                # The fake X server stays connected and never responds.
                if interrupt:
                    started = time.monotonic()
                    client.send_signal(signal.SIGINT)
                check(client.wait(timeout=2 if interrupt else 7) == (130 if interrupt else 1),
                      "Unexpected exit status while waiting for the blocked display")
                elapsed = time.monotonic() - started
        finally:
            path.unlink(missing_ok=True)
    diagnostic = log.read_text()
    expected = "interrupted while waiting" if interrupt else "initialization timed out after 5 seconds"
    check(expected in diagnostic and "No session launched." in diagnostic,
          "Missing bounded display startup diagnostic")
    check("requesting H.264" not in diagnostic and "live media connection started" not in diagnostic,
          "Blocked display should leave the host launch path untouched")
    check(elapsed < (2 if interrupt else 7), "Blocked display shutdown deadline exceeded")
    label = "Ctrl+C" if interrupt else "watchdog"
    print(f"[display] Silent X11 handshake interrupted by {label} in {round(elapsed * 1000)} ms")


def startup_checks(stack, host, client_env, app_id):
    unresponsive_display(stack, client_env, 183, ["stream", ENDPOINT, app_id], False)
    info = server_info(host)
    check(info is not None and info.findtext("state", "").endswith("_SERVER_FREE")
          and info.findtext("currentgame") == "0", "Display timeout altered the host session")
    clip = WORK / "empty-test-clip.bin"
    clip.touch(mode=0o600)
    unresponsive_display(stack, client_env, 184, ["video-fixture", str(clip)], True)


def pixel(window, x, y):
    data = window.get_image(x, y, 1, 1, X.ZPixmap, 0xFFFFFFFF).data
    blue, green, red = data[:3]
    if min(red, blue) > 130 and green < 95:
        return "M"
    channels = (red, green, blue)
    if max(channels) - min(channels) > 120:
        return "RGB"[channels.index(max(channels))]
    return None


def source_pattern(source):
    screen = source.screen()
    marker = screen.root.create_window(0, 0, 1280, 720, 0, screen.root_depth,
                                      X.InputOutput, X.CopyFromParent, background_pixel=MARKERS[0])
    marker.set_wm_name("Remote-only qualification marker")
    marker.map()
    source.sync()
    epoch = None
    current = 0

    def advance():
        nonlocal current, epoch
        if epoch is None:
            epoch = time.monotonic()
        index = int((time.monotonic() - epoch) / .40) % len(MARKERS)
        if current != index:
            current = index
            marker.change_attributes(background_pixel=MARKERS[index])
            marker.clear_area()
            source.sync()

    return advance


def locate_player(viewer):
    for view in viewer.screen().root.query_tree().children:
        try:
            title = view.get_wm_name()
            if (title and "Live video" in title and view.get_geometry().width >= 600
                    and view.get_attributes().map_state == X.IsViewable):
                return view
        except (error.BadWindow, error.BadMatch, error.BadDrawable):
            continue
    return None


def color_sequence(client, advance, viewer, label, size):
    observations = []

    def sample():
        check(client.poll() is None, "Client exited before all remote marker checks")
        advance()
        window = locate_player(viewer)
        if window is None:
            return None
        try:
            value = pixel(window, SAMPLE_X, SAMPLE_Y)
        except (error.BadWindow, error.BadMatch, error.BadDrawable):
            return None
        check(value != "M", f"Local-only overlay color appeared in the decoded window ({label})")
        if value and (not observations or observations[-1] != value):
            observations.append(value)
        return ("".join(observations), window) if len(observations) >= size else None

    result, window = wait_for(f"{label} remote marker sequence", 8, sample)
    check(result in "RGB" * 4, f"Unexpected {label} remote marker sequence {result}")
    return result, window


def check_overlay(client, viewer, window, advance):
    screen = viewer.screen()
    root = screen.root
    location = root.translate_coords(window, SAMPLE_X, SAMPLE_Y)
    overlay = root.create_window(location.x - 40, location.y - 40, 80, 80, 0,
                                 screen.root_depth, X.InputOutput, X.CopyFromParent,
                                 background_pixel=OVERLAY, override_redirect=True)
    try:
        overlay.map()
        overlay.configure(stack_mode=X.Above)
        viewer.sync()
        check(pixel(root, location.x, location.y) == "M",
              "Local-only overlay did not cover the sampled renderer location")
        until = time.monotonic() + 1.6
        while time.monotonic() < until:
            check(client.poll() is None, "Client exited during local-only overlay check")
            advance()
            time.sleep(.025)
    finally:
        overlay.destroy()
        viewer.sync()
    # X11 can leave stale pixels after uncovering an unbacked software window.
    # Clear that disposable region to distinguish stale local paint from a
    # magenta frame arriving again through the decoder.
    neutral = window.create_gc(foreground=screen.black_pixel)
    try:
        window.fill_rectangle(neutral, SAMPLE_X - 40, SAMPLE_Y - 40, 80, 80)
        viewer.sync()
    finally:
        neutral.free()


def static_frame_check(client, viewer):
    def see_red():
        check(client.poll() is None, "Client exited while opening the valid static stream")
        window = locate_player(viewer)
        if window is not None:
            try:
                if pixel(window, SAMPLE_X, SAMPLE_Y) == "R":
                    return True
            except (error.BadWindow, error.BadMatch, error.BadDrawable):
                pass
        return None

    wait_for("first static red frame", 8, see_red)
    time.sleep(11)  # Exceed the first-frame budget with an already presented still picture.
    check(client.poll() is None and see_red(), "Presented static video did not keep streaming")
    print("[video] Successfully presented still frame stayed active beyond 10 seconds")


def check_shared_worker(contents):
    # The output device runs in its own crash barrier. Decoding uses the
    # same isolated SDK worker as transport and video, on distinct channels.
    roles = ("stereo-worker", "video-decoder", "common-c")
    channels = [re.search(rf"core\.{role}: core channel (\d+)", contents) for role in roles]
    check(contents.count("core.tsuki: shared SDK User worker") == 1
          and all(channels) and len({m[1] for m in channels}) == len(roles),
          "Expected one SDK worker with distinct transport, video and audio channels")
    print("[audio] Transport, video and Opus share one SDK User worker")


def stream_check(stack, source, viewer, client_env, app_id, audio_sink, vaapi_recovery=False):
    advance = source_pattern(source)
    log = WORK / "client-stream.log"
    command = "watch" if sys.argv[1:] == ["--embedded"] else "stream"
    args = [CLIENT, command, ENDPOINT, app_id]
    if audio_sink:
        args.append("--audio")
    if vaapi_recovery:
        args = ["/test/vaapi-tests", "--ignored", "--exact",
                "session::tests::live_vaapi_decoder_fallback", "--nocapture"]
        client_env = dict(client_env, MOONLIGHT_TEST_LIVE_ENDPOINT=ENDPOINT,
                          MOONLIGHT_TEST_LIVE_APP=app_id)
    client = start(stack, args, client_env, log)

    if vaapi_recovery:
        def recovered():
            check(client.poll() is None, "VA-API test process exited before network recovery")
            advance()
            return True if "[decode] software recovery presented after network IDR" in log.read_text() else None

        wait_for("new software-presented network IDR", 14, recovered)
    if not audio_sink and not vaapi_recovery:
        static_frame_check(client, viewer)
    before, window = color_sequence(client, advance, viewer, "pre-overlay", 5)
    if audio_sink:
        pulse, pactl, source_pactl, tone, host_env = audio_sink

        def audible():
            check(client.poll() is None, "Client exited before real wire audio")
            listing = pactl("-f", "json", "list", "sink-inputs")
            sinks = pactl("-f", "json", "list", "sinks")
            if sinks.returncode != 0 or listing.returncode != 0 or "first decoded stereo packet queued to SDL" not in log.read_text():
                return None
            sink_index = next(item["index"] for item in json.loads(sinks.stdout)
                              if item["name"] == "moonlight_viewer")
            for stream in json.loads(listing.stdout):
                if (stream["properties"].get("media.name") == f"{CLIENT_NAME} Stereo"
                        and not stream["corked"] and stream["sink"] == sink_index):
                    return int(stream["properties"]["application.process.id"]), stream["index"]
            return None

        worker_pid, stream_id = wait_for("active sink receiving real wire Opus", 8, audible)
        check_shared_worker(log.read_text())
        worker_status = Path(f"/proc/{worker_pid}/status").read_text()
        check(f"PPid:\t{client.pid}\n" in worker_status, "Viewer sink is not owned by the stream's worker")
        # A host may create a separate managed sink for the session. Locate
        # its actual capture monitor on the private source server, where the
        # fixture host is the only recorder. Move just our synthetic tone.
        recorders = source_pactl("-f", "json", "list", "source-outputs")
        sources = source_pactl("-f", "json", "list", "sources")
        check(recorders.returncode == sources.returncode == 0, "Source monitor query failed")
        recording = json.loads(recorders.stdout)
        check(len(recording) == 1, "Missing or ambiguous host recorder")
        monitors = [item["name"] for item in json.loads(sources.stdout)
                    if item["index"] == recording[0]["source"] and item["name"].endswith(".monitor")]
        check(len(monitors) == 1, "Host recorder is not using a private sink monitor")
        sink_name = monitors[0].removesuffix(".monitor")
        inputs = source_pactl("-f", "json", "list", "sink-inputs")
        check(inputs.returncode == 0, "Unable to identify the synthetic source stream")
        tone_inputs = [item["index"] for item in json.loads(inputs.stdout)
                       if item["properties"].get("application.process.id") == str(tone.pid)]
        check(len(tone_inputs) == 1, "Synthetic source stream is absent or ambiguous")
        check(source_pactl("move-sink-input", str(tone_inputs[0]), sink_name).returncode == 0,
              "Unable to route synthetic tones to the approved private monitor")
        try:
            stereo_tones(read_monitor(host_env, "source", sink=sink_name), .35, (440, 880))
            print("[audio] Source monitor still active during stream")
            stereo_tones(read_monitor(client_env, "viewer", stream_id), .35, (440, 880))
        except RuntimeError:
            client.send_signal(signal.SIGINT)
            client.wait(timeout=5)
            for command in (("list", "source-outputs"), ("list", "sink-inputs")):
                listing = source_pactl(*command).stdout.decode(errors="replace")
                for line in listing.splitlines():
                    if any(word in line for word in ("Source:", "Sink:", "Mute:", "Corked:", "media.name")):
                        print(f"[source] {line.strip()}")
            raise
        print("[audio] Viewer monitor independently confirmed wire tones at 440 Hz left and 880 Hz right")
        print("[audio] Real network Opus decoded into the playing private viewer sink")
        stop_process(pulse)
        wait_for("viewer audio failure", 3,
                 lambda: True if "[audio] output unavailable:" in log.read_text() else None)
        check(not Path(f"/proc/{worker_pid}").exists(), "Viewer audio subprocess survived sink loss")
        check(client.poll() is None, "Viewer audio loss stopped video")
    check_overlay(client, viewer, window, advance)
    after, window = color_sequence(client, advance, viewer, "post-overlay", 6)
    if audio_sink:
        check(source_pactl("info").returncode == 0 and tone.poll() is None,
              "Source audio server or tone generator stopped during viewer failure")

    stopping = time.monotonic()
    client.send_signal(signal.SIGINT)
    check(client.wait(timeout=5) == 0, "Client failed to stop cleanly")
    elapsed_ms = round(1000 * (time.monotonic() - stopping))
    contents = log.read_text()
    check("live media connection started" in contents and "first video access unit" in contents
          and "first decoded planar frame" in contents and "first renderer submit returned" in contents
          and "transport worker joined" in contents and "local decoder and SDL window released" in contents,
          "Client log did not include the full live session and cleanup sequence")
    if vaapi_recovery:
        check_vaapi_recovery(contents)
    if audio_sink:
        check("[audio] negotiated stereo Opus" in contents
              and "[audio] output unavailable:" in contents and "video continues without audio" in contents
              and "[audio] worker joined" in contents,
              "Private sink loss did not degrade to video-only")
        print("[audio] Same-session private client sink loss preserved playback")
    check(all(w.id != window.id for w in viewer.screen().root.query_tree().children),
          "Viewer X11 window survived a clean stop")
    print(f"[video] Remote pixels {before} before overlay, {after} afterward. No local magenta feedback.")
    print(f"[stop] Ctrl+C exit in {elapsed_ms} ms. Transport joined and window destroyed.")
    for line in contents.splitlines():
        if line.startswith(("first ", "video totals:", "transport worker joined ")):
            print(f"[client] {line}")


def check_vaapi_recovery(contents):
    opened = "[decode] VA-API device opened"
    hardware = "[decode] hardware frame verified and downloaded at negotiated depth/chroma"
    fault = re.findall(r"injecting output failure at network sequence (\d+) after (\d+) hardware presents", contents)
    acquired = re.findall(r"output frame leases acquired (\d+), released (\d+)", contents)
    recovered = re.findall(r"software recovery presented after network IDR sequence (\d+)", contents)
    requested = "active transport requested a fresh IDR"
    check(contents.count(opened) == contents.count(hardware) == 1
          and len(fault) == len(acquired) == len(recovered) == 1
          and contents.count(requested) == 1, "Incomplete or repeated VA-API recovery transitions")
    failed_seq, presents = map(int, fault[0])
    leased, released = map(int, acquired[0])
    new_seq = int(recovered[0])
    check(0 < (new_seq - failed_seq) % (1 << 32) < 1 << 31,
          "Recovery IDR must be newer than the faulted network unit")
    check(presents >= 5 and presents <= leased == released,
          "Hardware output lease imbalance during fallback")
    check(contents.index(opened) < contents.index(hardware) < contents.index("injecting output failure") <
          contents.index("output frame leases acquired") < contents.index(requested) <
          contents.index("software recovery presented after network IDR"),
          "Expected hardware present, fault, release, IDR request and software recovery in order")
    host = (WORK / "host-start.log").read_text()
    check(host.count("entered GET /launch route") == 1
          and contents.count("live media connection started") == 1
          and "/resume" not in host, "Recovery did not stay inside one launch and transport")
    print(f"[vaapi] {presents} hardware presents, {leased}/{released} leases released, "
          f"fault at network sequence {failed_seq}, software presented IDR {new_seq}")


def read_monitor(env, label, stream_id=None, *, sink=None):
    sink = sink or f"moonlight_{label}"
    monitor = subprocess.run(
        ["timeout", "--signal=INT", "2s", "parec", "--raw",
         "--format=s16le" if sys.byteorder == "little" else "--format=s16be",
         "--rate=48000", "--channels=2", "--latency-msec=30",
         f"--device={sink}.monitor",
         *([] if stream_id is None else [f"--monitor-stream={stream_id}"])],
        env=env, timeout=4, capture_output=True,
    )
    check(monitor.returncode == 124 and len(monitor.stdout) >= 48_000 * 4,
          f"{label} monitor returned {monitor.returncode}, {len(monitor.stdout)} bytes: "
          f"{monitor.stderr.decode(errors='replace').strip()}")
    return array.array("h", monitor.stdout)


def stereo_tones(samples, seconds, expected):
    start = int(48_000 * seconds)
    for channel, frequency in enumerate(expected):
        segment = samples[2 * start + channel:2 * (start + 24_000) + channel:2]
        check(len(segment) == 24_000, "Stereo output ended before the tone window")

        def energy(hz):
            # Short windows tolerate asynchronous clocks and brief underflows.
            angle = math.tau * hz / 48_000
            tones = [complex(math.cos(i * angle), math.sin(i * angle)) for i in range(960)]
            return sum(abs(sum(sample * tone for sample, tone in
                               zip(segment[start:start + 960], tones))) ** 2
                       for start in range(0, len(segment), 960))

        expected_energy = energy(frequency)
        other_energy = energy(1320 - frequency)
        check(expected_energy > 8 * other_energy,
              f"Wrong tone on channel {channel} after {seconds} seconds "
              f"(peak PCM {max(map(abs, segment))}, energies {expected_energy:.2g}/{other_energy:.2g})")


def audio_disk_check():
    # SDL's disk driver needs a filename. Give it this one anonymous output
    # through the worker, without making the test directory writable by plugins.
    with os.fdopen(os.memfd_create("stereo.raw"), "rb") as output:
        fd = output.fileno()
        env = dict(os.environ, XDG_DATA_HOME=str(WORK / "audio-data"),
                   SDL_AUDIODRIVER="disk", SDL_AUDIO_DISK_OUTPUT_FILE=f"/proc/self/fd/{fd}")
        playback = subprocess.run([CLIENT, "audio-fixture"], env=env, text=True, timeout=10,
                                  pass_fds=(fd,), capture_output=True)
        check(playback.returncode == 0, f"Audio disk fixture failed: {playback.stderr}")
        samples = array.array("h", output.read())
    check("2 concealed" in playback.stdout and "800 submitted" in playback.stdout,
          f"Expected two concealed losses and all 800 submissions in the audio fixture: {playback.stdout}")
    stereo_tones(samples, .5, (440, 880))
    stereo_tones(samples, 2.5, (880, 440))
    print("[audio] SDL disk independently confirmed 440/880 Hz then 880/440 Hz, with two concealed losses")


def private_pulse(stack, label):
    work = WORK / f"pulse-{label}"
    runtime = work / "run"
    runtime.mkdir(mode=0o700, parents=True)
    name = f"moonlight_{label}"
    settings = dict(XDG_RUNTIME_DIR=str(runtime),
                    DBUS_SESSION_BUS_ADDRESS=f"unix:path={runtime / 'bus'}",
                    PULSE_SERVER=f"unix:{runtime / 'pulse/native'}", PULSE_SINK=name, SDL_AUDIODRIVER="pulseaudio")
    env = dict(os.environ, **settings, XDG_CONFIG_HOME=str(work / "config"),
               XDG_STATE_HOME=str(work / "state"), XDG_DATA_HOME=str(work / "data"))

    def pactl(*args):
        return subprocess.run(["pactl", *args], env=env, timeout=2, capture_output=True)

    start(stack, ["dbus-daemon", "--session",
                  f"--address=unix:path={runtime / 'bus'}", "--nofork"], env, work / "bus.log")
    start(stack, ["pipewire"], env, work / "pipewire.log")
    start(stack, ["wireplumber"], env, work / "policy.log")
    pulse = start(stack, ["pipewire-pulse"], env, work / "pulse.log")
    wait_for(f"private {label} Pulse socket", 6,
             lambda: True if pactl("info").returncode == 0 else None)
    check(pactl("load-module", "module-null-sink", f"sink_name={name}").returncode == 0,
          f"Private {label} Pulse null sink did not start")
    # PipeWire can acknowledge module creation before the sink is selectable.
    wait_for(f"private {label} Pulse null sink selection", 6,
             lambda: True if pactl("set-default-sink", name).returncode == 0 else None)
    return settings, pulse, pactl


def audio_disconnect_check():
    with contextlib.ExitStack() as stack:
        settings, pulse, _ = private_pulse(stack, "loss")
        work = WORK / "pulse-loss"
        env = dict(os.environ, XDG_DATA_HOME=str(work / "data"), **settings)
        log = work / "client.log"
        client = start(stack, [CLIENT, "audio-fixture"], env, log)

        def playing():
            check(client.poll() is None, f"Audio fixture failed before private Pulse loss: {log.read_text()}")
            return True if "first decoded stereo packet queued to SDL" in log.read_text() else None

        wait_for("playback into the private Pulse sink", 5, playing)
        time.sleep(.30)
        stop_process(pulse)
        status = client.wait(timeout=6)
        check(status == 1,
              f"Expected isolated Pulse loss to return fixture status 1, got {status}: {log.read_text()}")
        check("[audio] output unavailable:" in log.read_text()
              and "[audio] worker joined after output became unavailable" in log.read_text(),
              "Pulse loss did not release the audio subprocess and report a fallback")
    print("[audio] Stopping private Pulse during playback did not abort the client")


def session_preflight(env, app_id):
    result = subprocess.run([CLIENT, "resume-status", ENDPOINT], env=env,
                            capture_output=True, text=True, timeout=5)
    check(result.returncode == 0 and "pinned and paired host:" in result.stdout
          and f"current app {app_id}\n" in result.stdout and "Using standard GameStream resume and quit" in result.stdout,
          f"Unexpected authenticated status: {result.stdout}{result.stderr}")
    observed = "this paired view reports free" if app_id == "0" else "session owner are unknown"
    check(observed in result.stdout, f"Incorrect activity or owner status: {result.stdout}")


def retained_instance():
    for process in Path("/proc").iterdir():
        if not process.name.isdecimal():
            continue
        try:
            command = (process / "cmdline").read_bytes()
            if command == b"/usr/bin/sleep\0" + b"73.51\0":
                # Apart from its PID, preserve the process's kernel start time.
                start_time = (process / "stat").read_text().rsplit(")", 1)[1].split()[19]
                return process.name, start_time
        except (FileNotFoundError, ProcessLookupError):
            continue
    return None


def retained_status_check(client_env, observer_env, app_id):
    instance = wait_for("disposable retained application after disconnect", 3, retained_instance)
    session_preflight(client_env, app_id)
    session_preflight(observer_env, "0")
    session_preflight(client_env, app_id)
    check(retained_instance() == instance, "Read-only checks disturbed the retained application instance")
    log = (WORK / "host-start.log").read_text()
    check("/resume" not in log and "/cancel" not in log,
          "The status checks unexpectedly produced a resume or cancel request")
    print("[resume-status] Launcher saw the retained app; separately paired observer saw a free view")
    print("[resume-status] Retained process and start time unchanged; zero resume or quit requests")


def main():
    isolated()
    os.umask(0o077)
    audio = sys.argv[1:] == ["--audio"]
    retained = sys.argv[1:] == ["--resume-status"]
    vaapi_recovery = sys.argv[1:] == ["--vaapi-recovery"]
    if audio:
        audio_disk_check()
        audio_disconnect_check()
    with contextlib.ExitStack() as stack:
        host_env, source = virtual_display(stack, "source", 181)
        client_env, viewer = virtual_display(stack, "viewer", 182)
        check(host_env["DISPLAY"] != client_env["DISPLAY"], "Test requires distinct virtual displays")
        audio_sink = None
        if audio:
            source_settings, _, source_pactl = private_pulse(stack, "source")
            viewer_settings, viewer_pulse, viewer_pactl = private_pulse(stack, "viewer")
            host_env.update(source_settings)
            client_env.update(viewer_settings)
            tone = start(stack, ["ffmpeg", "-nostdin", "-loglevel", "error", "-re",
                          "-f", "lavfi", "-i", "aevalsrc=0.25*sin(2*PI*440*t)|0.25*sin(2*PI*880*t):s=48000",
                          "-device", "moonlight_source", "-f", "pulse", "Moonlight fixture source"],
                         host_env, WORK / "tone.log")
            check(tone.poll() is None, "Source FFmpeg exited before capture")
            stereo_tones(read_monitor(host_env, "source"), .65, (440, 880))
            print("[audio] Source monitor confirmed generated stereo")
            audio_sink = (viewer_pulse, viewer_pactl, source_pactl, tone, host_env)
        observer_env = None
        if retained:
            observer_config = WORK / "observer-config"
            observer_config.mkdir(mode=0o700)
            observer_env = dict(client_env, XDG_CONFIG_HOME=str(observer_config))
            unpaired = subprocess.run([CLIENT, "resume-status", ENDPOINT], env=observer_env,
                                      capture_output=True, text=True, timeout=5)
            check(unpaired.returncode != 0 and "no authenticated pairing profile" in unpaired.stderr,
                  "Unauthenticated status should fail closed")
        host = start(stack, ["/usr/bin/vibeshine", host_configuration(audio, retained)], host_env, WORK / "host-start.log")
        app_id = pair(stack, host, client_env, observer_env)
        if retained:
            session_preflight(client_env, "0")
            session_preflight(observer_env, "0")
        if not retained and not vaapi_recovery:
            startup_checks(stack, host, client_env, app_id)
        try:
            stream_check(stack, source, viewer, client_env, app_id, audio_sink, vaapi_recovery)
            if observer_env:
                retained_status_check(client_env, observer_env, app_id)
        except Exception:
            if audio:
                for filename in ("host.log", "host-start.log", "tone.log"):
                    if (path := WORK / filename).exists():
                        for line in path.read_text().splitlines():
                            if any(word in line.lower() for word in ("audio", "monitor", "sink")) or filename == "tone.log":
                                print(f"[{filename}] {line}")
            if (log := WORK / "client-stream.log").exists():
                for line in log.read_text().splitlines():
                    if line.startswith(("SDL window", "selected authenticated", "requesting H.264",
                                        "live media", "first ", "video totals:", "transport worker",
                                        "local decoder", f"{STORAGE_ID}:", "[audio]", "[decode]", "[test-vaapi]")):
                        print(f"[client] {line}")
            raise
    print("[pass] Isolated paired H.264 transport, virtual video, no feedback and clean stop")


if __name__ == "__main__":
    main()

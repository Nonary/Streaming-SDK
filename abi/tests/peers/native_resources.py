"""Open trusted linked providers through each binding's native resource API."""
from pathlib import Path
from tempfile import TemporaryDirectory


def native_resources(Scenario):
    s = Scenario("bridge")
    s.call("resource", b"blob", 3)
    s.error("resource", b"absent", diagnostic=b"missing resource or wrong kind")
    s.peer("scoped", b"\0\xff", b"\xff\0")
    s.call("scoped", b"\0\xff", b"\xff\0")
    s.run(subset=True, resources=True)
    with TemporaryDirectory(dir=Path.cwd()) as root:
        package, private = Path(root, "package"), Path(root, "data")
        package.mkdir()
        private.mkdir()
        _present(Scenario, str(package), str(private))
    _portable(Scenario)
    _encoder(Scenario)
    s = Scenario("diagnostics")
    s.call("lifecycle.pin_owner", "backend", None)
    s.error("lifecycle.pin_owner", "backend", 2, b"retiring provider or duplicate owner name")
    s.call("lifecycle.drop_owner", "backend", None)
    s.error("lifecycle.drop_owner", "backend", 1, b"missing pinned owner")
    # The cleanup diagnostic originates on a temporary logging thread.
    s.peer("diagnostics.record", dict(
        operation="provider.cleanup", action="Degrade", warning="Provider cleanup failed",
        outcome="The host continues teardown and may start another provider.",
        reason="Output busy", audit_id=None))
    s.call("lifecycle.warn_within", ["Output busy", 3_000_000_000], None)
    s.call("lifecycle.finish", result="finished")
    s.run(subset=True, resources=True)


def _present(Scenario, package, private):
    config = dict(id="org.example.linked", version="1.0.0", bundled_plugins=package)
    s = Scenario("native", dict(config, private_data=private))
    for name, role, claims in (("render", "video-render", []),
                               ("draw", "video-draw", ["picture.effect", "picture.view"]),
                               ("source", "video-source", []),
                               ("repair", "video-repair", []),
                               ("policy", "video-pacing", [])):
        policy = name == "policy"
        binding = dict(id="core.vrr" if policy else f"core.{role}.test",
                       name=name, contract=role + ("/1" if policy else "/2"), version="1.0.0")
        if name == "repair":
            binding["settings"] = [dict(key="enabled", kind="boolean", label="Repair", default=True)]
        if claims:
            binding["claims"] = claims
        s.call("register.pacing" if policy else "register.media",
               dict(binding=binding, entry=name), None)

    def lookup(method, resource, query, event, reply):
        s.peer("native." + event, reply)
        s.call(method, [dict(resource=resource, borrow=True), *query], reply)

    lookup("supported", "next", [0], "supported",
           dict(id="core.video-draw.test", contract="video-draw/2", version="1.0.0"))
    s.call("supported", [dict(resource="next"), 1], None)
    lookup("find_api", "imports", ["local", "example", 2, 8], "api", dict(major=2, size=8))
    s.call("find_api", [dict(resource="imports"), "local", "example", 2, 9], None)
    image = dict(kind=0, width=4, height=2, colour=0, name=None, id=19, content=[0., 0., 1., 1.])
    lookup("image", "frame", [2, 0], "image", image)
    source = "core.video-source.test"
    lookup("find_image", "frame", [2, 2, source], "image",
           dict(image, width=2, kind=2, name=source, id=21))
    s.call("find_image", [dict(resource="frame"), 2, 2, "unrelated"], None)
    s.error("image", [dict(resource="frame"), 1, 0], diagnostic=b"missing resource or wrong kind")

    def authorize(role):
        s.peer("native.authorize", dict(config, contract=role + ("/1" if role == "video-pacing" else "/2")), True)

    authorize("video-render")
    s.call("media.open", dict(contract="video-render/2", width=2, height=2, fps=60, format=1,
                              window="window", owner="owner"), 1)
    s.error("media.submit", b'{"id":42}\nabc', diagnostic=b"incorrect renderer frame size")
    s.call("media.submit", b'{"id":42}\nabcdef', True)
    s.call("media.submit", b'{"id":42,"overlay":1}\nabcdef', False)
    s.call("media.close", result=None)

    video = dict(width=4, height=2, format=1, fps=60, device="device", detail=2)
    authorize("video-draw")
    s.call("media.open", dict(video, contract="video-draw/2"), 1)
    s.call("media.viewport", [0, [0, 0, 1, 1]*2], [0.25, 0.0, 0.5, 1.0, 0.0, 0.0, 1.0, 1.0])
    s.call("media.redraw", [0, 811], False)
    s.call("media.redraw", [0, 812], True)
    s.call("media.effect", [0, "frame", 0, [0, 0, 1, 1]], True)
    s.call("media.layer", [0, "frame", 2, [0.25, 0, 0.75, 1]],
           dict(drawn=True, flags=3, area=[0.25, 0.0, 0.5, 1.0]))
    s.call("media.close", result=None)

    authorize("video-source")
    s.call("media.open", dict(video, contract="video-source/2"), 1)
    s.call("media.source", [0, 0], None)
    # Padding from the 16-byte input stride must not cross the wire.
    header = dict(id=21, width=2, height=2, format=1, stride=16, gpu=False)
    s.call("media.source", [0, 1], (header, b"\0\xff\n12345ABCDEFGH"))
    s.call("media.close", result=None)

    authorize("video-repair")
    s.call("media.open", dict(contract="video-repair/2", width=16, height=16,
                              format=1, flags=8, fps=60, detail=500), 1)
    s.error("media.repair", "frame", diagnostic=b"missing resource or wrong kind")
    s.call("media.repair", "reconstruct", dict(reconstructed=True, rtp=1477))
    s.call("media.repair", "original", dict(reconstructed=False, rtp=0))
    s.error("media.repair", "reject", 2, b"drawing failed, no fallback provider")
    s.call("media.active", result=[])
    s.error("media.repair", "reconstruct", 2, b"missing repair provider")
    s.call("media.close", result=None)

    authorize("video-pacing")
    s.call("pacing.load", result=None)
    s.call("pacing.open", [60, 120, 1, 1, 1, 0, 1, 1000, 9950, 120, 500, 1], None)
    s.call("pacing.planner", result=None)
    s.call("pacing.plan", [{}, [1000, 1111]], [10111, 1])
    s.call("pacing.graph", ["canvas", 0], 0)
    s.call("pacing.graph", ["canvas", 1], 1)
    s.call("pacing.close", result=None)
    s.call("pacing.unload", result=None)
    s.run(subset=True, resources=True)


def _portable(Scenario):
    stream = dict(session_id=1, generation=4, resuming=False, app_id=3,
                  width=640, height=480, fps=60, bitrate_bps=1000000, codec="H264",
                  bit_depth="Eight", chroma="Yuv420", hdr_requested=False, audio=True,
                  audio_duration_ms=5, controller=True, haptics_pcm=False)
    s = Scenario("portable", dict(observe=["raw"]))
    flags = dict(prepare=True, event=True, invoke=True, observe=True)
    done = dict(action="fulfilled", value=None)
    s.call("attach", result=dict(result=dict(done, value=flags), rollback=None))
    plane = dict(resource="plane", offset=7, stride=8, acquire_fence="ready")
    surface = dict(storage="dmabuf", fourcc=1, modifier=2**64-1)
    frame = dict(sequence=1, timestamp_ns=2, width=2, height=3)
    for registered in (False, True):
        selected = plane if registered else dict(plane, acquire_fence="plane")
        request = dict(stream=stream, media=dict(frame, surface=dict(surface, planes=[selected])))
        if not registered:
            s.error("observe_native", request, diagnostic=b"missing resource or wrong kind")
            continue
        borrowed = dict(view="plane0", offset=7, stride=8, size=0, acquire_fence="fence0")
        media = dict(frame, storage="dmabuf", kind="raw", format=1,
                     modifier=surface["modifier"], planes=[borrowed])
        s.peer("portable.observe", dict(stream=stream, media=media), done)
        s.call("observe_native", request, done)
    s.peer("portable.close", reply=done)
    s.call("close", result=done)
    s.run(subset=True, resources=True)


def _encoder(Scenario):
    from encoder_cases import CONFIG, OK, TIMING, completion, packet

    # The callback accepts only the handoff metadata. No hardware import.
    fmt = {"D3d11Texture": "Rgba8"}
    config = dict(CONFIG, input={"Native": fmt})
    route = dict(candidate="test", config=config)
    s = Scenario("encoder", {"provider": "callback"})
    s.peer("encoder.open", route, OK)
    s.call("open", route, OK)

    def image(name, sync):
        return dict(Native=dict(width=16, height=16, format=fmt, subresource_index=0,
                                color=None, resource=name, synchronization=sync, **TIMING))

    fence = {"WindowsFence": {"resource": "ready", "value": 99}}
    native = packet(image("screen", fence))
    s.error("retain", packet(image("ready", fence)), diagnostic=b"missing resource or wrong kind")
    s.error("retain_cv_pixel_buffer", native, 3, b"unsupported operation")
    s.call("retain", native, 1)
    # A lease keeps its owner live. It never grants another read.
    s.error("submit_retained", 1, diagnostic=b"Expected a live Core Video image lease")
    borrowed = image("texture", {"WindowsFence": {"resource": "fence", "value": 99}})
    s.peer("encoder.submit", (borrowed, b""), completion(False))
    s.call("submit", native, completion(False))
    s.call("retain", packet(image("screen", "Ready")), 2)
    s.call("release", 1, None)
    s.error("release", 1, diagnostic=b"Unknown encoder lease")
    s.peer("encoder.cleanup", None, OK)
    s.call("cleanup", result=None)
    s.call("release", 2, None)
    s.run(subset=True, resources=True)

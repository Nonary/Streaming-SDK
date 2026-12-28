"""Decoder packet maps, focused input and renderer-free compositor calls."""
from pathlib import Path


def native_frames(Scenario):
    private = Path.cwd() / "frames-data"
    private.mkdir(exist_ok=True)
    config = dict(id="org.example.frames", version="1.0.0",
                  bundled_plugins=str(Path("frames-package").resolve()))
    s = Scenario("native", dict(config, private_data=str(private)))

    s.peer("native.authorize", dict(config, contract="video-decode/1"), True)
    s.call("media.open", dict(contract="video-decode/1", width=2, height=2, format=1, fps=60), 1)
    meta = dict(tags=[0]*4, receive_us=0, reassembled_us=0, decode_submit_us=0,
                lost_packets=0, modeled_lead_us=0, capture_host_us=0)
    mapped = (b'{"idr":true,"critical_packets":1,"packets":'
              b'[{"size":3,"flags":2},{"size":1,"flags":1}]}\nabcd')
    s.call("media.send_packets", mapped, None)
    s.call("media.receive", result=(meta, b"cccccc"))
    s.call("media.metadata", dict(tags=[9, 0, 0, 0]), None)
    s.call("media.send", b"\n\xff", None)
    s.call("media.receive", result=(meta, b"\n"*6))
    s.call("media.keyframe", b"\n\xff", None)
    s.call("media.receive", result=(meta, b"\xff"*6))
    s.call("media.receive")
    s.call("media.close", result=None)

    s.peer("native.authorize", dict(config, contract="desktop-input/1"), True)
    s.call("media.open", dict(contract="desktop-input/1"), 1)
    pointer = dict(kind=3, code=1, width=2, height=2)
    s.call("media.desktop", pointer, None)
    key = dict(kind=1, code=65, key="F8", width=2, height=2, pressure=0.5, now_us=32)
    report = dict(kind=1, modifiers=0, x=65, y=1, pointer_id=32, phase=0, tool=0,
                  buttons=0, tilt=0, pressure=0.5, major=0.0, minor=0.0, rotation=0)
    s.call("media.focused", key, [report])
    s.call("media.focused", dict(pointer, watch=[0]), None)
    s.call("media.focused", dict(pointer, layer=0), [dict(report, x=66, pointer_id=0, pressure=0.0)])
    s.call("media.feedback", [0, 250], [1, 42, 250])
    s.call("media.feedback", [0, 251], None)
    s.call("media.reset", result=None)
    s.call("media.feedback", [0, 10], [0, 42, 10])
    s.call("media.close", result=None)

    # An empty compositor supports SDL operations without a display or a GPU.
    for role in ("video-draw/2", "video-source/2"):
        s.peer("native.authorize", dict(config, contract=role), True)
    video = dict(contract="video-draw/2", width=128, height=64, format=1, fps=60)
    s.call("draw.open", dict(video=video), None)
    s.call("draw.count", result=0)
    s.call("draw.redraw", 10, False)
    s.call("draw.sdl", [{}, 1, 100, 0], None)
    s.call("draw.reset", result=None)
    s.call("draw.viewport", result=[[0.0, 0.0, 1.0, 1.0]]*2)
    s.call("draw.close", result=None)
    s.run(prefix=("media.send", "media.keyframe", "media.receive", "media.desktop", "media.focused",
                  "media.feedback", "draw."), omitted={"draw.d3d11"})

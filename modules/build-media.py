"""Link Linux decode and render from the same SDK objects as a static build."""
from pathlib import Path
import os
import subprocess
import sys
import tempfile

sdk = Path(__file__).resolve().parent
target, hud = map(Path, sys.argv[1:3])
target.mkdir(exist_ok=True, parents=True)
cc, cxx = os.getenv("CC", "cc"), os.getenv("CXX", "c++")
shared = ["-shared", "-Wl,--no-as-needed"]
decode = "libstreaming_decode.so"
render = "libstreaming_render.so"


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def flags(*names):
    return subprocess.check_output(["pkg-config", "--cflags", "--libs", *names], text=True).split()


with tempfile.TemporaryDirectory() as tmp:
    work = Path(tmp)
    codec, presenter = [], []
    options = []
    if len(sys.argv) == 4:
        run("ar", "x", Path(sys.argv[3]).resolve(), cwd=work)
        presenter = [work/"present.o"]
        codec = sorted(set(work.glob("*.o")) - set(presenter))
        # Volk exports data pointers with names that collide with Vulkan
        # entry points. Namespace the dispatch table in both sets of objects.
        symbols = subprocess.check_output(["nm", "-g", "--defined-only", work/"volk_platform.o"],
                                          text=True).splitlines()
        names = [line.split()[-1] for line in symbols if line.split() and line.split()[-1].startswith("vk")]
        table = work/"volk.names"
        table.write_text("".join(f"{n} streaming_{n}\n" for n in names))
        for obj in codec + presenter:
            run("objcopy", "--redefine-syms", table, obj)
        options.append("-DM7_STATIC_PYRO")
    av = flags("libavcodec", "libavutil", "libswscale")
    sdl = flags("sdl3 >= 3.4.0", "freetype2", "gl")
    run(cc, "-O2", "-fPIC", *options, "-c", sdk/"client/decoder.c", "-o", work/"decoder.o", *av)
    run(cc, "-O2", "-fPIC", "-c", hud, "-o", work/"hud.o", *sdl)
    run(cc, "-O2", "-fPIC", "-c", sdk/"client/draw_gl.c", "-o", work/"draw_gl.o", *sdl)
    # Resolve the clock, timing and statistics calls against the host executable.
    # Decode owns the shared Vulkan device and dispatch table. Presentation uses
    # that same instance, so no frame or device crosses two copies of the codec.
    run(cxx, *shared, "-Wl,-soname,"+decode, "-o", target/decode, work/"decoder.o", *codec,
        *av, "-ldl", "-pthread")
    run(cxx, *shared, "-Wl,-soname,"+render, "-o", target/render, work/"hud.o", work/"draw_gl.o", *presenter,
        target/decode, *sdl, "-ldl", "-pthread")

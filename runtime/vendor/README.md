# Pinned transport sources

The default build works offline without the source of any application. These
are unmodified Git exports of the build inputs and accompanying licenses.
Use the following revisions when auditing or refreshing them. Keep the three
constants in ../build.rs in sync for builds using MOONLIGHT_COMMON_CHECKOUT.

| Directory | Repository | Commit | Included paths |
| --- | --- | --- | --- |
| common | https://github.com/Nonary/moonlight-common-c | 94c65fd364d17b223f00a8763c9a5d94a66cb8dd | src cmake CMakeLists.txt LICENSE.txt README.md |
| common/enet | https://github.com/cgutman/enet | 98dbb897ac4a7208038e0782cddedf89dcf0723a | include *.c CMakeLists.txt LICENSE README |
| common/nanors | https://github.com/sleepybishop/nanors | a9b1636f9c98dbfdd0daeaf6982ccd24d1c30f29 | rs.c rs.h deps LICENSE README.md |

## PyroWave

The Linux and Windows builds use the codec and framing sources from the Moonlight Qt
checkout at `91af1c8e60ff2b0c6dfe27caa455bab5762d6ad9`. The `pyro` directory
preserves the upstream paths for qmake. See [upstream revisions](pyro/pyrowave/VENDOR.txt),
[Qt license](pyro/LICENSE), [LZ4 terms](pyro/third-party/lz4/LICENSE) and the
licenses alongside the PyroWave, Granite, Vulkan and Volk sources. Only the
codec build inputs and supporting headers are needed. Refresh by exporting
the paths tracked here from the same Git revision, then run the Vulkan tests.

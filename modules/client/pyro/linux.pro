# Use the same Vulkan codec, framing and compression sources as Moonlight Qt.
TEMPLATE = lib
TARGET = m7pyro
CONFIG -= qt
CONFIG += staticlib c++17 release warn_off
isEmpty(MOONLIGHT_QT): MOONLIGHT_QT = $$clean_path($$PWD/../../../runtime/vendor/pyro)
include($$MOONLIGHT_QT/pyrowave/pyrowave.pri)
include($$MOONLIGHT_QT/pyrowave/compression/compression.pri)
FRAMING = $$MOONLIGHT_QT/app/streaming/video/pyrowave
INCLUDEPATH += $$FRAMING
SOURCES += $$PWD/renderer.cpp $$PWD/calibration.cpp $$FRAMING/pyrowaveframing.cpp
!contains(PYRO_LEGACY_10BIT, 1): DEFINES += M7_PYRO_CPU_UNORM16

# Build the Deck variant on cross-build hosts too. Toolchains without the
# shader tools retain the embedded programs. Never modify the shared checkout.
isEmpty(PYRO_DECK_SHADERS):system(command -v glslc >/dev/null && command -v patch >/dev/null): PYRO_DECK_SHADERS = 1
contains(PYRO_DECK_SHADERS, 1) {
    PW_COMMON = $$PW_DIR/pyrowave_common.cpp
    SOURCES -= $$PW_COMMON
    deck.input = PW_COMMON
    deck.output = deck_common.cpp
    deck.depends = $$PWD/pyrowave_common.cpp.patch $$PWD/wavelet_dequant.comp.patch $$PWD/idwt.comp.patch \
                   $$PW_DIR/shaders/idwt.comp $$PW_DIR/shaders/dwt_common.h \
                   $$PW_DIR/shaders/wavelet_dequant.comp $$PW_DIR/shaders/dwt_swizzle.h \
                   $$PW_DIR/shaders/dwt_quant_scale.h $$PW_DIR/shaders/constants.h
    deck.commands = patch --batch --fuzz=0 --no-backup-if-mismatch -o deck_dequant.comp $$PW_DIR/shaders/wavelet_dequant.comp $$PWD/wavelet_dequant.comp.patch && \
                    glslc -O --target-env=vulkan1.2 -I$$PW_DIR/shaders -DSTORAGE_MODE=0 -mfmt=c deck_dequant.comp -o deck_dequant.inc && \
                    patch --batch --fuzz=0 --no-backup-if-mismatch -o deck_idwt.comp $$PW_DIR/shaders/idwt.comp $$PWD/idwt.comp.patch && \
                    glslc -O --target-env=vulkan1.2 -I$$PW_DIR/shaders -DPRECISION=1 -DFP16=1 -mfmt=c deck_idwt.comp -o deck_idwt.inc && \
                    patch --batch --fuzz=0 --no-backup-if-mismatch -o deck_common.tmp ${QMAKE_FILE_IN} $$PWD/pyrowave_common.cpp.patch && \
                    mv deck_common.tmp ${QMAKE_FILE_OUT}
    deck.variable_out = SOURCES
    QMAKE_EXTRA_COMPILERS += deck
    QMAKE_CLEAN += deck_dequant.comp deck_dequant.inc deck_idwt.comp deck_idwt.inc deck_common.tmp
}

# Compile the presentation shaders into the archive. No runtime shader compiler.
CONFIG += link_pkgconfig
PKGCONFIG += sdl3
DEFINES += M7_PYRO_VULKAN
INCLUDEPATH += $$OUT_PWD
SOURCES += $$PWD/present.cpp
VERT = $$PWD/video.vert
FRAG = $$PWD/video.frag
COMPOSITE = $$PWD/composite.frag
composite.input = COMPOSITE
composite.output = composite.frag.h
composite.commands = glslangValidator -V --vn composite_frag -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
composite.depends = $$PWD/hud.glsl
composite.variable_out = HEADERS
composite.CONFIG = target_predeps
vertex.input = VERT
vertex.output = video.vert.h
vertex.commands = glslangValidator -V --vn video_vert -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
fragment.input = FRAG
fragment.output = video.frag.h
fragment.commands = glslangValidator -V --vn video_frag -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
motion.input = FRAG
motion.output = motion.comp.h
motion.commands = glslangValidator -V -S comp -DMOTION --vn motion_comp -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
resolve.input = FRAG
resolve.output = resolve.frag.h
resolve.commands = glslangValidator -V -DMOTION -DRESOLVE --vn resolve_frag -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
repair.input = FRAG
repair.output = repair.frag.h
repair.commands = glslangValidator -V -DREPAIR --vn repair_frag -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
measured.input = FRAG
measured.output = measured.frag.h
measured.commands = glslangValidator -V --target-env vulkan1.1 -DREPAIR -DMEASURE --vn measured_frag -o ${QMAKE_FILE_OUT} ${QMAKE_FILE_IN}
fragment.depends = $$PWD/hud.glsl
motion.depends = $$PWD/motion.glsl $$PWD/../core-repair/video.glsl
resolve.depends = $$motion.depends
repair.depends = $$PWD/hud.glsl $$PWD/../core-repair/video.glsl $$PWD/../core-repair/ffx_frameinterpolation.h
measured.depends = $$repair.depends
measured.variable_out = HEADERS
measured.CONFIG = target_predeps
vertex.variable_out = HEADERS
fragment.variable_out = HEADERS
motion.variable_out = HEADERS
resolve.variable_out = HEADERS
repair.variable_out = HEADERS
vertex.CONFIG = target_predeps
fragment.CONFIG = target_predeps
motion.CONFIG = target_predeps
resolve.CONFIG = target_predeps
repair.CONFIG = target_predeps
QMAKE_EXTRA_COMPILERS += vertex fragment motion resolve repair measured composite

# qmake cannot scan generated headers before the first build.
present_deps.target = present.o
present_deps.depends = video.vert.h video.frag.h motion.comp.h resolve.frag.h repair.frag.h measured.frag.h composite.frag.h
QMAKE_EXTRA_TARGETS += present_deps
SDL_LIBS = $$system(pkg-config --libs sdl3)
test_present.target = test_present
test_present.depends = libm7pyro.a $$PWD/test_present.cpp
test_present.commands = $(CXX) $(CXXFLAGS) $(INCPATH) $$PWD/test_present.cpp libm7pyro.a $$SDL_LIBS -ldl -pthread -o test_present
QMAKE_EXTRA_TARGETS += test_present
fixture.target = fixture
fixture.depends = libm7pyro.a $$PWD/fixture.cpp
fixture.commands = $(CXX) $(CXXFLAGS) $(INCPATH) $$PWD/fixture.cpp libm7pyro.a $$SDL_LIBS -ldl -pthread -o fixture
QMAKE_EXTRA_TARGETS += fixture

# In modular builds the presentation unit links against the decoder's dispatch table.
equals(STREAMING_SHARED, 1) {
    DEFINES += VOLK_DEFAULT_VISIBILITY
    QMAKE_CFLAGS -= -fvisibility=hidden
    QMAKE_CXXFLAGS -= -fvisibility=hidden
}

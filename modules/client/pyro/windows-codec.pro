# Shared codec, packet framing and compression for the Windows DLL and its
# standalone encoder fixture. The SDK carries the shaders and Vulkan headers.
TEMPLATE = lib
TARGET = m7pyrocodec
CONFIG -= qt debug_and_release debug_and_release_target build_all
CONFIG += staticlib release c++17 warn_off
DEFINES += NDEBUG

ROOT = $$clean_path($$PWD/../../../runtime/vendor/pyro)
include($$ROOT/pyrowave/pyrowave.pri)
include($$ROOT/pyrowave/compression/compression.pri)
SOURCES += $$ROOT/app/streaming/video/pyrowave/pyrowaveframing.cpp

win32-msvc {
    QMAKE_CFLAGS += /guard:cf /guard:ehcont
    QMAKE_CXXFLAGS += /MP /guard:cf /guard:ehcont
}

cmake_minimum_required(VERSION 3.16)
project(m7_core_vrr LANGUAGES CXX)
find_package(PkgConfig REQUIRED)
pkg_check_modules(AVUTIL REQUIRED IMPORTED_TARGET libavutil)
pkg_check_modules(SDL2 REQUIRED IMPORTED_TARGET sdl2)
add_library(core_vrr SHARED plugin.cpp ../pacing.cpp
    ../qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/vrrtimingcontroller.cpp)
target_compile_features(core_vrr PRIVATE cxx_std_17)
target_link_libraries(core_vrr PRIVATE PkgConfig::AVUTIL PkgConfig::SDL2)
set_target_properties(core_vrr PROPERTIES PREFIX "" OUTPUT_NAME "core.vrr"
    CXX_VISIBILITY_PRESET hidden VISIBILITY_INLINES_HIDDEN YES)
install(TARGETS core_vrr RUNTIME DESTINATION core-plugins LIBRARY DESTINATION core-plugins)
install(FILES video-pacing.json DESTINATION core-plugins)

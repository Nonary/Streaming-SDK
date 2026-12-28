cmake_minimum_required(VERSION 3.18)
project(m7_vrr_tests LANGUAGES CXX)

# Headless validation only. The plugin does not link Qt or the simulators.
find_package(PkgConfig REQUIRED)
pkg_check_modules(PACER_DEPS REQUIRED IMPORTED_TARGET libavutil sdl3>=3.4.0)
find_package(Qt6 REQUIRED COMPONENTS Core Test)
find_package(Python3 3.8 REQUIRED COMPONENTS Interpreter)
find_package(Threads REQUIRED)
set(CMAKE_CXX_STANDARD 17)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
# Some upstream fixtures perform setup within assert().
if(MSVC)
    add_compile_options(/UNDEBUG)
else()
    add_compile_options(-UNDEBUG)
endif()
enable_testing()
get_filename_component(root "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
set(native "${root}/..")
set(vrr "${root}/app/streaming/video/ffmpeg-renderers/pacer/vrr")
add_library(timing STATIC "${vrr}/vrrtimingcontroller.cpp" "${vrr}/vrrtargetwaiter.cpp"
    "${root}/app/streaming/vrrratepolicy.cpp")
target_compile_definitions(timing PUBLIC M7_QT_REPLAY_PRESETS)
target_link_libraries(timing PUBLIC PkgConfig::PACER_DEPS Threads::Threads)
function(suite name)
    add_executable(${name} ${name}.cpp ${ARGN})
    target_link_libraries(${name} PRIVATE timing)
    add_test(NAME ${name} COMMAND ${name})
endfunction()

# Keep the original M6 worker matrix, including the historical policy hashes.
suite(vrrbuffersim vrrstreamsimulator.cpp vrrstreamscenarios.cpp)
target_link_libraries(vrrbuffersim PRIVATE Qt6::Core)
add_test(NAME stress COMMAND vrrbuffersim --stress --budget-ms 30000 --cpu-budget-ms 5000)
set_tests_properties(stress PROPERTIES RUN_SERIAL ON)
foreach(name IN ITEMS vrrtimingcontroller intervalpolicybaseline productionpolicybaseline
                      phasetrajectory scheduledbuffer rollingquantile sourcegapsmoothing fixedrefresh
                      inputgoalintegration inputaccounting vrrtracemetrics incomingframetiming)
    suite(tst_${name})
endforeach()
target_link_libraries(tst_phasetrajectory PRIVATE Qt6::Core)
add_executable(tst_vrrbufferregressions tst_vrrbufferregressions.cpp)
target_link_libraries(tst_vrrbufferregressions PRIVATE timing)
add_test(NAME tst_vrrbufferregressions COMMAND "${Python3_EXECUTABLE}"
    "${CMAKE_CURRENT_SOURCE_DIR}/contracts.py" regressions $<TARGET_FILE:tst_vrrbufferregressions>)

add_library(replay STATIC vrrreplayconfig.cpp vrrreplaymodel.cpp)
target_link_libraries(replay PUBLIC timing Qt6::Core)
foreach(name IN ITEMS tst_vrrratepolicy tst_vrrreplayconfig)
    suite(${name})
    set_target_properties(${name} PROPERTIES AUTOMOC ON)
    target_link_libraries(${name} PRIVATE Qt6::Test)
endforeach()
target_link_libraries(tst_vrrreplayconfig PRIVATE replay)
add_executable(vrrqueuesim vrrqueuesim.cpp)
target_link_libraries(vrrqueuesim PRIVATE replay)
add_test(NAME vrrqueuesim COMMAND "${Python3_EXECUTABLE}"
    "${CMAKE_CURRENT_SOURCE_DIR}/contracts.py" queues $<TARGET_FILE:vrrqueuesim>)

# Exercise the actual M7 provider bindings in addition to the controller tests.
add_library(adapter STATIC "${native}/pacing.cpp")
# Do not link or inherit the historical worker's presets for M7 playback.
target_sources(adapter PRIVATE "${vrr}/vrrtimingcontroller.cpp")
target_link_libraries(adapter PUBLIC PkgConfig::PACER_DEPS Threads::Threads)
add_executable(pacing_sweep "${native}/tests/pacing_sweep.cpp")
target_link_libraries(pacing_sweep PRIVATE adapter)
target_compile_features(pacing_sweep PRIVATE cxx_std_20)
add_test(NAME pacing_sweep COMMAND pacing_sweep)
add_test(NAME pacing_sweep_10_near_refresh COMMAND pacing_sweep --near-refresh)

# Run the same executable against a built Windows DLL or this local plugin.
set_target_properties(timing adapter PROPERTIES POSITION_INDEPENDENT_CODE ON)
add_library(test_provider MODULE "${native}/core-vrr/plugin.cpp")
target_link_libraries(test_provider PRIVATE adapter)
add_executable(scheduled_vrr "${native}/tests/scheduled_vrr.cpp")
target_link_libraries(scheduled_vrr PRIVATE PkgConfig::PACER_DEPS)
target_compile_features(scheduled_vrr PRIVATE cxx_std_20)
add_test(NAME scheduled_vrr COMMAND scheduled_vrr $<TARGET_FILE:test_provider>)
add_executable(repair_pacing "${native}/core-repair/test_pacing.cpp")
target_link_libraries(repair_pacing PRIVATE PkgConfig::PACER_DEPS)
add_test(NAME repair_pacing COMMAND repair_pacing $<TARGET_FILE:test_provider>)

# Optional Qt launcher input. Playback owns its own SDL2 context.
QT += gui
CONFIG += c++17
INCLUDEPATH += $$quote($$PWD/..)
HEADERS += $$PWD/padrouter.h $$PWD/paddevices.h
win32 {
    LIBS += -lxinput9_1_0
    isEmpty(SDL3_DIR):SDL3_DIR = $$(SDL3_DIR)
    !isEmpty(SDL3_DIR) {
        SDL3_DIR = $$clean_path($$SDL3_DIR)
        DEFINES += LAUNCHER_SDL_GAMEPAD
        INCLUDEPATH += $$quote($$SDL3_DIR/include)
        exists($$SDL3_DIR/include/x64/SDL3/SDL.h):INCLUDEPATH += $$quote($$SDL3_DIR/include/x64)
        LIBS += $$quote($$SDL3_DIR/lib/x64/SDL3.lib)
    }
} else:packagesExist(sdl3) {
    CONFIG += link_pkgconfig
    PKGCONFIG += sdl3
    DEFINES += LAUNCHER_SDL_GAMEPAD
}

#pragma once

#include "padrouter.h"
#ifdef LAUNCHER_SDL_GAMEPAD
#include <SDL3/SDL.h>
#endif
#ifdef Q_OS_WIN
#include <windows.h>
#include <Xinput.h>
#endif

namespace StreamingQt::LauncherInput {
#ifdef LAUNCHER_SDL_GAMEPAD
inline const char *sdlFamily(SDL_GamepadType type) {
  switch (type) {
  case SDL_GAMEPAD_TYPE_PS3:
  case SDL_GAMEPAD_TYPE_PS4:
  case SDL_GAMEPAD_TYPE_PS5:
    return "playstation";
  case SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_PRO:
  case SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_LEFT:
  case SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_RIGHT:
  case SDL_GAMEPAD_TYPE_NINTENDO_SWITCH_JOYCON_PAIR:
#if SDL_VERSION_ATLEAST(3, 4, 0)
  case SDL_GAMEPAD_TYPE_GAMECUBE:
#endif
    return "nintendo";
  case SDL_GAMEPAD_TYPE_XBOX360:
  case SDL_GAMEPAD_TYPE_XBOXONE:
    return "xbox";
  default:
    return "standard";
  }
}
#endif

// Turn a deliberate left-stick tilt into one D-pad press until released.
inline unsigned stickDirection(int x, int y, unsigned held) {
  const int engage = 18000, release = 10000;
  if ((held == bit(Left) && x < -release) || (held == bit(Right) && x > release) ||
      (held == bit(Up) && y < -release) || (held == bit(Down) && y > release)) return held;
  if (qMax(qAbs(x), qAbs(y)) < engage) return 0;
  return qAbs(x) >= qAbs(y) ? bit(x < 0 ? Left : Right) : bit(y < 0 ? Up : Down);
}

// Launcher-only adapter. It neither owns nor injects playback input.
class PadDevices {
public:
  PadDevices(const PadDevices &) = delete;
  PadDevices &operator=(const PadDevices &) = delete;
#ifndef LAUNCHER_SDL_GAMEPAD
  PadDevices() = default;
#else
  PadDevices() { startGamepads(); }
  ~PadDevices() { releaseForPlayback(); }
private:
  void startGamepads() {
    sdl = SDL_InitSubSystem(SDL_INIT_GAMEPAD);
    restartPending = false;
    if (sdl) {
      restoreEvents = SDL_GamepadEventsEnabled();
      SDL_SetGamepadEventsEnabled(false);
    }
  }
public:
#endif
  // Drop SDL's device backends too. The viewer runs in another process
  // and can take ownership of the same hardware while we're hidden.
  void releaseForPlayback() {
    suspend();
#ifdef LAUNCHER_SDL_GAMEPAD
    if (sdl) {
      SDL_SetGamepadEventsEnabled(restoreEvents);
      SDL_QuitSubSystem(SDL_INIT_GAMEPAD);
    }
    sdl = false;
    restartPending = true;
#endif
  }
  void suspend() {
    sticks.clear();
#ifdef LAUNCHER_SDL_GAMEPAD
    for (auto pad : pads)
      SDL_CloseGamepad(pad);
    pads.clear();
#endif
  }

  QVector<Sample> samples() {
#ifdef LAUNCHER_SDL_GAMEPAD
    if (restartPending)
      startGamepads();
    if (sdl) {
      // Use one enumeration backend, so an Xbox pad seen by both APIs cannot
      // emit the same action twice. SDL reports face buttons by position.
      SDL_UpdateGamepads();
      int count = 0;
      auto ids = SDL_GetGamepads(&count);
      QVector<Sample> result;
      for (int i = 0; i < count; ++i) {
        auto id = ids[i];
        auto pad = pads.value(id);
        if (!pad) {
          pad = SDL_OpenGamepad(id);
          if (!pad)
            continue;
          pads.insert(id, pad);
        }
        constexpr SDL_GamepadButton buttons[] = {
            SDL_GAMEPAD_BUTTON_SOUTH, SDL_GAMEPAD_BUTTON_EAST,
            SDL_GAMEPAD_BUTTON_WEST, SDL_GAMEPAD_BUTTON_NORTH,
            SDL_GAMEPAD_BUTTON_DPAD_UP, SDL_GAMEPAD_BUTTON_DPAD_DOWN,
            SDL_GAMEPAD_BUTTON_DPAD_LEFT, SDL_GAMEPAD_BUTTON_DPAD_RIGHT,
            SDL_GAMEPAD_BUTTON_LEFT_SHOULDER, SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER};
        unsigned mask = 0;
        for (unsigned j = 0; j < Count; ++j)
          if (SDL_GetGamepadButton(pad, buttons[j]))
            mask |= 1u << j;
        sticks[id] = stickDirection(SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTX),
                                    SDL_GetGamepadAxis(pad, SDL_GAMEPAD_AXIS_LEFTY), sticks.value(id));
        mask |= sticks[id];
        result.append({id, sdlFamily(SDL_GetGamepadType(pad)), mask});
      }
      SDL_free(ids);
      for (auto it = pads.begin(); it != pads.end();) {
        if (!SDL_GamepadConnected(it.value())) {
          SDL_CloseGamepad(it.value());
          sticks.remove(it.key());
          it = pads.erase(it);
        } else {
          ++it;
        }
      }
      return result;
    }
#endif
    QVector<Sample> result;
#ifdef Q_OS_WIN
    constexpr WORD buttons[] = {
        XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT,
        XINPUT_GAMEPAD_DPAD_RIGHT, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_RIGHT_SHOULDER};
    for (DWORD i = 0; i < XUSER_MAX_COUNT; ++i) {
      XINPUT_STATE state{};
      if (XInputGetState(i, &state) != ERROR_SUCCESS) {
        sticks.remove(i);
        continue;
      }
      unsigned mask = 0;
      for (unsigned j = 0; j < Count; ++j)
        if (state.Gamepad.wButtons & buttons[j])
          mask |= 1u << j;
      sticks[i] = stickDirection(state.Gamepad.sThumbLX, -int(state.Gamepad.sThumbLY), sticks.value(i));
      mask |= sticks[i];
      result.append({unsigned(i), "xbox", mask});
    }
#endif
    return result;
  }

private:
  QHash<unsigned, unsigned> sticks;
#ifdef LAUNCHER_SDL_GAMEPAD
  bool sdl = false, restartPending = false, restoreEvents = false;
  QHash<SDL_JoystickID, SDL_Gamepad *> pads;
#endif
};
} // namespace StreamingQt::LauncherInput

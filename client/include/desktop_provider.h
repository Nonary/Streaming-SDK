#pragma once
#include <stdint.h>

// Normalized SDL input from the focused viewer, after local shortcuts.
// No clipboard contents, background keystrokes or window handles are sent.
enum {
  M7_KEY_DOWN = 1, M7_KEY_UP, M7_MOUSE_DOWN, M7_MOUSE_UP, M7_MOUSE_MOVE,
  M7_MOUSE_WHEEL, M7_TOUCH_DOWN, M7_TOUCH_UP, M7_TOUCH_MOVE,
  M7_ABSOLUTE_POINTER = 1, M7_SWAP_BUTTONS = 2, M7_REVERSE_SCROLL = 4,
  M7_TRACKPAD = 8,
  // Why this plugin gets the event, if not because it claimed the input.
  M7_INPUT_WATCH = 16, // it claims nothing and only watches. Reports are ignored
  M7_INPUT_LAYER = 32, // for its video-draw/1 layer, by position or focus
};
typedef struct {
  uint32_t kind, flags, modifiers; // Shift 1, Ctrl 2, Alt 4, GUI 8
  uint32_t code; // SDL scancode or physical mouse button (left, middle, right, X1, X2 = 1..5)
  uint32_t width, height; // logical window size
  int32_t x, y, dx, dy; // logical pixels, wheel ticks in dx/dy
  int64_t finger; // touch events only
} M7DesktopEventV1;

// Supply at most capacity reports. Return 0 to consume, M7_DESKTOP_DEFAULT
// to delegate this event to the linked mapper, other negatives on failure.
// Keep mappings stable across press/release. The host owns held state.
enum {
  M7_DESKTOP_DEFAULT = -2,
  M7_SEND_KEY = 1,      // x = Windows virtual key 1..255, y = pressed 0/1
  M7_SEND_BUTTON,       // x = mouse button 1..5, y = pressed 0/1
  M7_SEND_RELATIVE,     // x, y = relative pixel deltas
  M7_SEND_ABSOLUTE,     // x, y = logical position
  M7_SEND_SCROLL,       // x, y = horizontal and vertical wheel ticks
};
typedef struct {
  uint32_t kind, modifiers;
  int32_t x, y;
} M7DesktopReportV1;

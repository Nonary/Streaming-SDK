#pragma once
#include <stdint.h>

// Some things only one plugin can control, such as frame pacing, a key, or
// where the picture goes. A plugin that wants one of them can still work with
// others that want the same. Its author names them in its own binding:
//
//   "supports": {"core.vrr": ">=1.9, <2"}
//
// Nothing changes for the supported plugin. Its author has to do nothing.
//
// The new plugin goes in front. The host still opens, resets and closes every
// plugin itself, the supported one first and last. All other calls go to the
// front, and what the front leaves out goes straight to the one behind it. What
// the front does implement, it passes on when the other one should take part.
// A desktop-input/1 plugin just returns M7_DESKTOP_DEFAULT for that.
//
// These are alternatives to a function. If you replace the function alone, the
// host stops using the alternative, since it would go around your version:
//   video-pacing/1  plan_with_proposal and the playout exports (plan),
//                   capture_stats_with_window (capture_stats)
//   video-filter/1  schedule and extra (filter)
typedef struct {
  uint32_t size;
  const char *id, *contract, *version; // version is NULL if its binding has none
  const void *table; // its M7MediaV1 table, or M7PacingV1 for video-pacing/1
  void *context;     // first argument of its functions
} M7SupportedV1;

// Export as m7_support_v1. Called once before this plugin's open, unless none
// of the plugins it supports is installed, so it has to work alone too. next
// holds the ones directly behind it, by ID, until this plugin closes. With more
// than one, every function has to be yours, since the host cannot pick between
// them. Return 0, or anything else to decline. Then the one behind runs alone.
typedef int32_t (*M7SupportV1)(const char *contract, const M7SupportedV1 *next, uint32_t count);

static inline const M7SupportedV1 *m7_supported(const M7SupportedV1 *next, uint32_t count, uint32_t i) {
  return i < count ? (const M7SupportedV1 *)((const char *)next + (uint64_t)i * next->size) : 0;
}

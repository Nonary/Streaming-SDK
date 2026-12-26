#pragma once
#include <stdint.h>

// Stack continuation for a host operation. Every participant must mark
// that operation "stackable". The symbol names preserve the original C ABI.
// A dependency orders its provider before the consumer at initialization.
// Only plugin_api.h exposes the custom APIs of direct dependencies.
//
// The host opens and closes each plugin, the inner one first and last.
// Calls start at the front. What the front leaves out goes to the next
// plugin. A desktop mapper can return M7_DESKTOP_DEFAULT to continue.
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

// Export as m7_support_v1. Called before open when there is a next
// provider. The array is valid until close. Check IDs when a wrapper
// requires a specific neighbor. Return zero to accept or decline with a
// nonzero result to let the remaining providers continue.
typedef int32_t (*M7SupportV1)(const char *contract, const M7SupportedV1 *next, uint32_t count);

static inline const M7SupportedV1 *m7_supported(const M7SupportedV1 *next, uint32_t count, uint32_t i) {
  return i < count ? (const M7SupportedV1 *)((const char *)next + (uint64_t)i * next->size) : 0;
}

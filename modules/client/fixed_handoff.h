// Presenter-thread state. A free texture, a target time and a composed-frame
// statistic are not proof that our preceding picture was displayed.
#pragma once
#include <stdint.h>

typedef struct {
  uint64_t pending, submitted, flip;
} M7FixedHandoff;

enum { M7_HANDOFF_STALE_US = 100000, M7_HANDOFF_MARGIN_US = 1000 };
static inline int m7_handoff_confirm(M7FixedHandoff *h, uint64_t id, uint64_t flip, uint64_t now) {
  if (!id || id != h->pending || !flip || flip < h->submitted || flip > now || now-flip >= M7_HANDOFF_STALE_US) return 0;
  h->pending = 0;
  h->flip = flip;
  return 1;
}
// Called *after* CPU rendering/flush and only with an open admission gate.
// Re-anchor on every real flip, including on fractional-refresh displays.
static inline uint64_t m7_handoff_refresh(uint64_t flip, uint64_t period, uint64_t ready) {
  if (!period || !flip || ready < flip || ready-flip >= M7_HANDOFF_STALE_US) return 0; // synchronized ASAP
  uint64_t steps = (ready-flip + M7_HANDOFF_MARGIN_US + period-1) / period;
  return flip + steps*period;
}
// SetTargetTime is the start of eligibility, not the intended display time.
static inline uint64_t m7_handoff_eligibility(uint64_t refresh, uint64_t period) {
  return refresh ? refresh - period/3 : 0;
}

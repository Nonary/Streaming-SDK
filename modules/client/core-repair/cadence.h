#pragma once
#include "../frame_timing.h"

// Keep source phase independent of delivery, decode and display samples.
// A trial phase is only usable if the normal pacing window still has room.
typedef struct {
  M7FrameMeta last;
  uint64_t id;
  uint32_t epoch, gaps[7], count, cursor, cooldown;
} Cadence;

static inline int consecutive(const M7FrameMeta *a, const M7FrameMeta *b) {
  return a->tags[2] && b->tags[2] && a->tags[3] == b->tags[3] &&
         a->tags[0] + 1u == b->tags[0] && !a->lost_packets && !b->lost_packets;
}

static inline int repair_candidate(Cadence *s, uint32_t epoch, uint64_t id,
                                   const M7FrameMeta *b,
                                   uint32_t threshold_us, uint32_t *phase_rtp) {
  const M7FrameMeta *a = &s->last;
  uint32_t gap = b->tags[1] - a->tags[1]; // wrapping 90 kHz clock
  int candidate = 0;
  if (!s->id || s->id + 1 != id || epoch != s->epoch || !consecutive(a, b) ||
      !gap || gap > 4500) {
    s->count = s->cursor = s->cooldown = 0;
  } else {
    if (s->cooldown) --s->cooldown;
    else if (s->count >= 5) {
      uint32_t sorted[7];
      for (unsigned i = 0; i < s->count; ++i) {
        unsigned j = i;
        while (j && sorted[j-1] > s->gaps[i]) { sorted[j] = sorted[j-1]; --j; }
        sorted[j] = s->gaps[i];
      }
      uint32_t period = sorted[s->count / 2];
      // An on-time picture after an early one is already back on phase.
      uint32_t prior = s->gaps[(s->cursor+6) % 7];
      uint32_t slot = period + (prior < period ? period - prior : 0);
      if (period >= 300 && period <= 3000 &&
          sorted[1] * 10 >= period * 9 && sorted[s->count-2] * 10 <= period * 11 &&
          gap * 2 <= period * 3 && gap > slot &&
          (gap - slot) * 100 >= threshold_us * 9) {
        *phase_rtp = a->tags[1] + slot;
        candidate = 1;
        s->cooldown = 4;
      }
    }
    s->gaps[s->cursor] = gap;
    s->cursor = (s->cursor + 1) % 7;
    if (s->count < 7) ++s->count;
  }
  s->last = *b;
  s->epoch = epoch;
  s->id = id;
  return candidate;
}

// Estimate the next nominal slot from the preceding presentation. Reject
// stale anchors, including an unaccepted submission or a broken source chain.
static inline int repair_has_time(uint64_t previous, uint64_t now, uint32_t ticks, uint32_t margin) {
  uint64_t period = (ticks * 100ull + 4) / 9;
  if (!previous || !ticks || ticks > 4500 || previous > UINT64_MAX - period) return 0;
  uint64_t slot = previous + period;
  return slot >= now && slot - now >= margin && slot - now <= 40000;
}

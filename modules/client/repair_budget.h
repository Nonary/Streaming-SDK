#pragma once
#include <stdint.h>

// The decoder and presenter share one thread. Part of the queue before
// decode can be the preceding picture's hold. Charging all of it again
// on the next hold makes the submission lead collapse every other frame.
// Retain the 4 ms allowance for old hosts. Only credit a longer overlap
// when we observed the actual hold. First-packet age includes all of it.
// A full interval already queued always rules out another hold.
enum { M7_REPAIR_AGE_US = 25000, M7_REPAIR_OVERLAP_US = 4000,
       M7_REPAIR_GOAL_BP = 9950 };
typedef struct { uint64_t begin, end; } M7RepairHold;
static inline uint64_t m7_repair_overlap_us(M7RepairHold hold, uint64_t reassembled,
                                             uint64_t submit) {
  if (!reassembled) return 0;
  uint64_t start = hold.begin > reassembled ? hold.begin : reassembled;
  uint64_t end = hold.end < submit ? hold.end : submit;
  return end > start ? end-start : 0;
}

static inline uint64_t m7_repair_queue_charge_for_hold_us(uint64_t queued, uint64_t period,
                                                         uint64_t overlap) {
  if (queued >= period) return queued;
  if (overlap < M7_REPAIR_OVERLAP_US) overlap = M7_REPAIR_OVERLAP_US;
  return queued > overlap ? queued - overlap : 0;
}
static inline uint64_t m7_repair_queue_charge_us(uint64_t queued, uint64_t period) {
  return m7_repair_queue_charge_for_hold_us(queued, period, 0);
}

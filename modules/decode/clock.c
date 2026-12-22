// The app and decoder must timestamp frames in the same clock domain.
#include <stdint.h>
static uint64_t (*now_us)(void);
void ml_decoder_init_v1(uint64_t (*clock)(void)) { now_us = clock; }
uint64_t ml_frame_clock(void) { return now_us(); }

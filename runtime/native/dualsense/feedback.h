#pragma once
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
void ml_pad_local_feedback(uint16_t low, uint16_t high, uint16_t milliseconds);
void ml_pad_rumble(uint16_t pad, uint16_t low, uint16_t high);
void ml_pad_trigger_rumble(uint16_t pad, uint16_t left, uint16_t right);
void ml_pad_request_motion(uint16_t pad, uint8_t type, uint16_t rate);
uint16_t ml_pad_motion_rate(uint8_t type);
void ml_pad_light(uint16_t pad, uint8_t r, uint8_t g, uint8_t b);
void ml_pad_output(uint16_t pad, uint16_t mask, const uint8_t *levels);
void ml_pad_adaptive(uint16_t pad, uint8_t flags, uint8_t left_type,
                     uint8_t right_type, uint8_t *left, uint8_t *right);
void ml_pad_haptics(uint16_t pad, uint32_t sequence, const uint8_t *pcm, uint16_t frames);
void ml_pad_speaker(uint16_t pad, uint64_t owner, uint32_t generation, uint32_t sequence,
                    uint64_t position, uint16_t flags, const uint8_t *pcm, uint16_t frames);
#ifdef __cplusplus
}
#endif

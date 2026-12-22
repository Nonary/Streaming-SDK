#pragma once

#include "packets.h"
#include <stddef.h>

// The provider is used serially by one playback or calibration session.
// A successful decode writes tightly packed Y, Cb, Cr and returns their total
// byte count. A bad access unit is skippable; other negative results are fatal.
#ifdef __cplusplus
extern "C" {
#endif

typedef struct Provider Provider;
Provider *m7_pyro_open_v2(int profile, int width, int height);
void m7_pyro_close(Provider *);
int m7_pyro_decode_planes(Provider *, const uint8_t *wire, size_t wire_bytes,
                          const M7PyroPacket *map, size_t count, uint32_t critical,
                          const M7PyroPlanes *planes);
int m7_pyro_decode_v2(Provider *, const uint8_t *wire, size_t wire_bytes,
                      const M7PyroPacket *map, size_t count, uint32_t critical,
                      uint8_t *pixels, size_t capacity);
int m7_pyro_decode(Provider *, const uint8_t *wire, size_t wire_bytes,
                   uint8_t *pixels, size_t capacity);
// Borrowed until the next decode or close on this instance.
const char *m7_pyro_last_failure(Provider *);

#ifdef __cplusplus
}
#endif

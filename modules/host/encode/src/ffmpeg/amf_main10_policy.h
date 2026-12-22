#ifndef VIBE_FFMPEG_AMF_MAIN10_POLICY_H
#define VIBE_FFMPEG_AMF_MAIN10_POLICY_H

#include <stdint.h>

static inline int vibe_amf_main10_adapter(uint32_t vendor, uint32_t device) {
  return vendor == 0x1002 && device == 0x7340;
}

static inline int vibe_amf_main10_needed(int64_t actual) {
  const int64_t compatible = (INT64_C(1) << 48) | (INT64_C(4) << 32) | (INT64_C(31) << 16);
  return (actual & ~INT64_C(0xffff)) == compatible;
}

/* local belongs to a private AMF device context for this open attempt. */
static inline int vibe_amf_main10_with_version(int64_t *local, int (*open)(void *), void *opaque) {
  const int64_t actual = *local;
  if (!vibe_amf_main10_needed(actual)) return open(opaque);

  const int64_t minimum = (INT64_C(1) << 48) | (INT64_C(4) << 32) | (INT64_C(32) << 16);
  *local = minimum;
  const int status = open(opaque);
  *local = actual;
  return status;
}

#endif

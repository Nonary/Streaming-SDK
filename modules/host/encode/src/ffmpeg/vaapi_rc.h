#ifndef VIBE_FFMPEG_VAAPI_RC_H
#define VIBE_FFMPEG_VAAPI_RC_H

#include <stdint.h>
#include <libavcodec/avcodec.h>

enum vibe_vaapi_rate_control {
  VIBE_VAAPI_AUTO = 0,
  VIBE_VAAPI_CQP = 1,
  VIBE_VAAPI_CBR = 2,
  VIBE_VAAPI_VBR = 4
};

struct vibe_vaapi_entrypoint { uint32_t rate_control, max_slices; };

struct vibe_vaapi_caps {
  struct vibe_vaapi_entrypoint low_power, normal;
  int verified, intel;
};

struct vibe_vaapi_plan {
  uint32_t rate_control;
  int low_power, slices, buffer_size, qp;
};

struct vibe_vaapi_policy {
  int (*select)(void *, const struct vibe_vaapi_caps *, struct vibe_vaapi_plan *);
  void *opaque;
};

int vibe_vaapi_configure(AVCodecContext *, enum AVPixelFormat, AVDictionary **,
                         const struct vibe_vaapi_policy *);

#endif

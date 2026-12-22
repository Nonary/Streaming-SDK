/* Private C bridge shared by the platform allocators and libavcodec. */
#ifndef VIBE_FFMPEG_ABI_H
#define VIBE_FFMPEG_ABI_H

#include <stdint.h>
#include <libavcodec/avcodec.h>

struct vibe_hdr {
  uint32_t red[2], green[2], blue[2], white[2];
  uint32_t max_luminance, min_luminance, max_cll, max_fall;
};

struct vibe_encoder {
  AVCodecContext *codec;
  AVFrame *source, *scaled, *cpu, *gpu;
  AVFrame *deferred; /* Borrows the prepared cpu or gpu frame owned above. */
  int deferred_error;
  AVPacket *packet;
  struct SwsContext *scale;
#if defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VIBE_FFMPEG_VULKAN_DMA)
  struct vibe_dma *dma;
#endif
};

int vibe_submit_gpu(struct vibe_encoder *, int64_t pts, int force_key,
                    const struct vibe_hdr *);
int vibe_encoder_has_deferred(const struct vibe_encoder *);

#ifdef _WIN32
int vibe_qsv_d3d11_pool_frame(const AVCodecContext *, void *texture, AVFrame *, int copy);
enum vibe_amf_main10_result { VIBE_AMF_MAIN10_OVERRIDE = 1, VIBE_AMF_MAIN10_CONTEXT_UNAVAILABLE = 2 };
#ifdef VIBE_FFMPEG_AMF_MAIN10
int vibe_amf_main10_open(AVCodecContext *, const AVCodec *, AVDictionary **, int *compatibility);
#endif
#endif

#if defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VIBE_FFMPEG_VULKAN_DMA)
enum vibe_dma_status { VIBE_DMA_INCOMPATIBLE = 3, VIBE_DMA_PENDING = 4 };
int vibe_encoder_stop_dma(struct vibe_encoder *);
#endif

#endif

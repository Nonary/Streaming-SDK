#ifndef VIBESHINE_FFMPEG_DMABUF_VULKAN_H
#define VIBESHINE_FFMPEG_DMABUF_VULKAN_H

#include <stdint.h>
#include <libavcodec/avcodec.h>

struct vibe_vulkan_dma;
struct vibe_vulkan_dma *vibe_vulkan_dma_create(void);
void vibe_vulkan_dma_free(struct vibe_vulkan_dma *converter);
/* FFmpeg can derive by PCI product ID. Match the exact render or primary node
 * to distinguish two identical GPUs when the operator pins a device. */
int vibe_vulkan_verify_render_node(const AVBufferRef *device, const AVBufferRef *render);
#ifdef __linux__
int vibe_vulkan_probe_render_node(const AVBufferRef *device, uint32_t *node_major,
                                  uint32_t *node_minor);
#endif

/* Use the device and frame pool pinned by codec. source_drm owns a DRM PRIME
 * descriptor and has completed acquire synchronization. output is empty on
 * entry and receives one frame only after the RGB read has completed. */
int vibe_vulkan_dma_convert(struct vibe_vulkan_dma *converter,
                            AVCodecContext *codec, AVFrame *output,
                            AVFrame *source_drm,
                            enum AVPixelFormat source_sw);
#endif

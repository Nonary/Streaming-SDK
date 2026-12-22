/* DRM descriptor ownership and GPU video processing. libavcodec
 * owns the encoder pool and the device. The provider never maps input pixels
 * into process memory on this path. */
#include "abi.h"
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_drm.h>
#ifdef VIBE_FFMPEG_VAAPI_DMA
#include <libavutil/hwcontext_vaapi.h>
#include <va/va_drmcommon.h>
#include <va/va_vpp.h>
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
#include "dmabuf_vulkan.h"
#endif

#ifdef __FreeBSD__
#include <sys/ioctl.h>

/* drm-kmod uses the Linux UAPI payload layout with native FreeBSD ioctl
 * command encoding. These kernel headers are not required in userspace. */
struct vibe_export_sync_file {
  uint32_t flags;
  int32_t fd;
};

struct vibe_sync_file_info {
  char name[32];
  int32_t status;
  uint32_t flags, num_fences, pad;
  uint64_t fence_info;
};

_Static_assert(sizeof(struct vibe_export_sync_file) == 8, "dma-buf sync-file export layout");
_Static_assert(sizeof(struct vibe_sync_file_info) == 56, "sync-file info layout");

int vibe_freebsd_export_acquire_fence(int dma_fd) {
  // DMA_BUF_SYNC_READ waits for existing DMA-BUF writes. drm-kmod creates
  // the returned sync-file descriptor with close-on-exec.
  struct vibe_export_sync_file fence = {.flags = 1, .fd = -1};
  if (ioctl(dma_fd, _IOWR('b', 2, struct vibe_export_sync_file), &fence) < 0)
    return AVERROR(errno);
  return fence.fd >= 0 ? fence.fd : AVERROR(EIO);
}

int vibe_freebsd_acquire_fence_status(int fd) {
  // A zero fence count asks for the aggregate status without fence details.
  // poll readability alone cannot distinguish a failed FreeBSD fence.
  struct vibe_sync_file_info info = {0};
  if (ioctl(fd, _IOWR('>', 4, struct vibe_sync_file_info), &info) < 0)
    return AVERROR(errno);
  return info.status <= 1 ? info.status : AVERROR(EIO);
}
#endif

struct vibe_dma_plane { int fd; uint32_t pitch, offset; };
struct vibe_dma_input {
  uint32_t width, height, fourcc, planes;
  uint64_t modifier;
  struct vibe_dma_plane plane[AV_DRM_MAX_PLANES];
  int matrix, primaries, transfer, full;
};

#if defined(__linux__) && defined(VIBE_FFMPEG_VAAPI_DMA)
struct vibe_vaapi_plane {
  uint32_t fourcc, width, height, planes;
  uint64_t modifier;
  struct vibe_dma_plane plane[AV_DRM_MAX_PLANES];
};
#endif

struct vibe_dma {
#ifdef VIBE_FFMPEG_VAAPI_DMA
  VADisplay display;
  VAConfigID va_config;
  VAContextID va_process;
  VASurfaceID va_source;
  VASurfaceID va_output;
  AVFrame *va_source_lease;
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
  struct vibe_vulkan_dma *vulkan;
#endif
};

struct input_format {
  uint32_t drm;
  enum AVPixelFormat pixels;
  unsigned planar, bytes_per_sample;
#ifdef VIBE_FFMPEG_VAAPI_DMA
  unsigned va_fourcc, va_rt_format;
#endif
};

static const struct input_format *describe_format(uint32_t drm) {
#define FOURCC(a, b, c, d) ((uint32_t)(a) | (uint32_t)(b) << 8 | (uint32_t)(c) << 16 | (uint32_t)(d) << 24)
#ifdef VIBE_FFMPEG_VAAPI_DMA
#define INPUT(a,b,c,d,pixels,planar,bytes,va,rt) {FOURCC(a,b,c,d), AV_PIX_FMT_##pixels, planar, bytes, VA_FOURCC_##va, VA_RT_FORMAT_##rt}
#else
#define INPUT(a,b,c,d,pixels,planar,bytes,va,rt) {FOURCC(a,b,c,d), AV_PIX_FMT_##pixels, planar, bytes}
#endif
  static const struct input_format supported[] = {
    INPUT('X','R','2','4', BGR0, 0, 4, BGRX, RGB32),
    INPUT('A','R','2','4', BGRA, 0, 4, BGRA, RGB32),
    INPUT('X','B','2','4', RGB0, 0, 4, RGBX, RGB32),
    INPUT('A','B','2','4', RGBA, 0, 4, RGBA, RGB32),
    INPUT('N','V','1','2', NV12, 1, 1, NV12, YUV420),
    INPUT('P','0','1','0', P010, 1, 2, P010, YUV420_10),
#if !defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VA_FOURCC_X2R10G10B10)
    INPUT('X','R','3','0', X2RGB10, 0, 4, X2R10G10B10, RGB32_10),
#endif
#if !defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VA_FOURCC_X2B10G10R10)
    INPUT('X','B','3','0', X2BGR10, 0, 4, X2B10G10R10, RGB32_10),
#endif
#if !defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VA_FOURCC_A2R10G10B10)
    INPUT('A','R','3','0', X2RGB10, 0, 4, A2R10G10B10, RGB32_10),
#endif
#if !defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VA_FOURCC_A2B10G10R10)
    INPUT('A','B','3','0', X2BGR10, 0, 4, A2B10G10R10, RGB32_10),
#endif
  };
#undef INPUT
#undef FOURCC
  for (size_t i = 0; i < sizeof(supported) / sizeof(supported[0]); ++i) {
    if (drm == supported[i].drm) return &supported[i];
  }
  return NULL;
}

static void free_descriptor(void *opaque, uint8_t *data) {
  (void)opaque;
  AVDRMFrameDescriptor *descriptor = (AVDRMFrameDescriptor *)data;
  for (int i = 0; i < descriptor->nb_objects; ++i) close(descriptor->objects[i].fd);
  free(descriptor);
}

static int attach_drm_source(AVFrame *frame, const struct vibe_dma_input *input,
                             const struct input_format *format) {
  const unsigned visible_planes = format->planar ? 2 : 1;
  // An explicit modifier may require additional auxiliary planes. Implicit
  // layouts do not carry enough evidence to import without a checked fallback.
  if (input->planes < visible_planes || input->planes > AV_DRM_MAX_PLANES ||
      (input->modifier == 0 && input->planes != visible_planes) ||
      input->modifier == UINT64_C(0x00ffffffffffffff) || input->width == 0 ||
      input->height == 0 || input->width > INT_MAX || input->height > INT_MAX)
    return VIBE_DMA_INCOMPATIBLE;

#ifdef __FreeBSD__
  // drm-kmod does not expose allocation identity through fstat. A single
  // packed linear plane needs no inference about shared objects.
  if (format->planar || input->planes != 1 || input->modifier != 0)
    return VIBE_DMA_INCOMPATIBLE;
#endif

  AVDRMFrameDescriptor *descriptor = calloc(1, sizeof(*descriptor));
  if (!descriptor) return AVERROR(ENOMEM);
  descriptor->nb_layers = 1;
  AVDRMLayerDescriptor *layer = &descriptor->layers[0];
  layer->format = input->fourcc;
  layer->nb_planes = input->planes;
#ifndef __FreeBSD__
  struct stat objects[AV_DRM_MAX_PLANES];
#endif

  for (unsigned i = 0; i < input->planes; ++i) {
    const struct vibe_dma_plane *plane = &input->plane[i];
#ifdef __FreeBSD__
    if (!plane->pitch) goto invalid;
#if PTRDIFF_MAX < UINT32_MAX
    if (plane->pitch > PTRDIFF_MAX) goto invalid;
#endif
    const off_t size = lseek(plane->fd, 0, SEEK_END);
    if (size <= 0 || lseek(plane->fd, 0, SEEK_SET) != 0) goto invalid;
#else
    struct stat info;
    if (fstat(plane->fd, &info) < 0 || info.st_size <= 0 || !plane->pitch) goto invalid;
    const off_t size = info.st_size;
#endif
    const uint64_t width = input->width;
    const uint64_t height = input->height;
    const uint64_t bytes = format->bytes_per_sample;
    uint64_t span = (uint64_t)plane->offset + 1;
    // Tiled and compressed layouts are opaque. The driver validates their
    // pitch and modifier metadata. Only linear storage has row-byte bounds.
    if (input->modifier == 0 && i < visible_planes) {
      const uint64_t active = i == 0 ? width * bytes : ((width + 1) / 2) * bytes * 2;
      const uint64_t rows = i == 0 ? height : (height + 1) / 2;
      if (plane->pitch < active) goto invalid;
      span = (uint64_t)plane->offset + (rows - 1) * plane->pitch + active;
    }
    if (span > (uint64_t)size || size > PTRDIFF_MAX) goto invalid;

    int index = 0;
#ifndef __FreeBSD__
    while (index < descriptor->nb_objects &&
           (objects[index].st_ino != info.st_ino || objects[index].st_dev != info.st_dev)) ++index;
#endif
    if (index == descriptor->nb_objects) {
      const int duplicate = fcntl(plane->fd, F_DUPFD_CLOEXEC, 0);
      if (duplicate < 0) {
        const int error = errno;
        free_descriptor(NULL, (uint8_t *)descriptor);
        return AVERROR(error);
      }
      descriptor->objects[index] = (AVDRMObjectDescriptor){duplicate, (size_t)size,
                                                           input->modifier};
#ifndef __FreeBSD__
      objects[index] = info;
#endif
      ++descriptor->nb_objects;
    }
    layer->planes[i] = (AVDRMPlaneDescriptor){index, plane->offset, plane->pitch};
  }

  frame->buf[0] = av_buffer_create((uint8_t *)descriptor, sizeof(*descriptor), free_descriptor,
                                    NULL, AV_BUFFER_FLAG_READONLY);
  if (!frame->buf[0]) {
    free_descriptor(NULL, (uint8_t *)descriptor);
    return AVERROR(ENOMEM);
  }
  frame->data[0] = (uint8_t *)descriptor;
  frame->format = AV_PIX_FMT_DRM_PRIME;
  frame->width = (int)input->width;
  frame->height = (int)input->height;
  frame->colorspace = input->matrix;
  frame->color_primaries = input->primaries;
  frame->color_trc = input->transfer;
  frame->color_range = input->full ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
  return 0;

invalid:
  free_descriptor(NULL, (uint8_t *)descriptor);
  return AVERROR_INVALIDDATA;
}

#ifdef VIBE_FFMPEG_VAAPI_DMA
static int vaapi_ready(struct vibe_dma *dma) {
  if (!dma->va_source_lease) return 1;
  if (vaSyncSurface2(dma->display, dma->va_output, UINT64_C(100000000)) == VA_STATUS_SUCCESS)
    return 1;
  VASurfaceStatus state;
  return vaQuerySurfaceStatus(dma->display, dma->va_output, &state) == VA_STATUS_SUCCESS &&
      state == VASurfaceReady;
}

static int vaapi_release_source(struct vibe_dma *dma) {
  if (!dma->va_source_lease) return 0;
  const VAStatus status = vaDestroySurfaces(dma->display, &dma->va_source, 1);
  av_frame_free(&dma->va_source_lease);
  return status == VA_STATUS_SUCCESS ? 0 : AVERROR(EIO);
}

static int vaapi_start(struct vibe_dma *dma, AVCodecContext *codec) {
  if (dma->display) return dma->va_process != VA_INVALID_ID ? 0 : VIBE_DMA_INCOMPATIBLE;
  AVHWDeviceContext *device = (AVHWDeviceContext *)codec->hw_device_ctx->data;
  AVVAAPIDeviceContext *va = device->hwctx;
  dma->display = va->display;
  dma->va_config = dma->va_process = VA_INVALID_ID;
  if (vaCreateConfig(dma->display, VAProfileNone, VAEntrypointVideoProc, NULL, 0,
                     &dma->va_config) != VA_STATUS_SUCCESS) return VIBE_DMA_INCOMPATIBLE;
  if (vaCreateContext(dma->display, dma->va_config, codec->width, codec->height,
                      VA_PROGRESSIVE, NULL, 0, &dma->va_process) != VA_STATUS_SUCCESS)
    return VIBE_DMA_INCOMPATIBLE;
  return 0;
}

#ifdef __linux__
int vibe_encoder_prepare_vaapi_lut(struct vibe_encoder *enc, struct vibe_vaapi_plane out[2]) {
  if (vibe_encoder_has_deferred(enc)) return AVERROR(EBUSY);
  if (enc->dma && enc->dma->va_source_lease) return AVERROR(EIO);
  if (enc->codec->pix_fmt != AV_PIX_FMT_VAAPI || !enc->codec->hw_frames_ctx)
    return VIBE_DMA_INCOMPATIBLE;
  const AVHWDeviceContext *device = (const AVHWDeviceContext *)enc->codec->hw_device_ctx->data;
  const AVVAAPIDeviceContext *va = device->hwctx;
  const int ten_bit = enc->cpu->format == AV_PIX_FMT_P010LE;
  if (!ten_bit && enc->cpu->format != AV_PIX_FMT_NV12) return VIBE_DMA_INCOMPATIBLE;

  av_frame_unref(enc->gpu);
  int status = av_hwframe_get_buffer(enc->codec->hw_frames_ctx, enc->gpu, 0);
  if (status < 0) return status;
  const VASurfaceID surface = (VASurfaceID)(uintptr_t)enc->gpu->data[3];
  VADRMPRIMESurfaceDescriptor exported = {0};
  if (vaExportSurfaceHandle(va->display, surface, VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2,
          VA_EXPORT_SURFACE_WRITE_ONLY | VA_EXPORT_SURFACE_SEPARATE_LAYERS,
          &exported) != VA_STATUS_SUCCESS) return VIBE_DMA_INCOMPATIBLE;

  status = VIBE_DMA_INCOMPATIBLE;
  if (exported.num_layers != 2 || exported.num_objects == 0 ||
      exported.num_objects > AV_DRM_MAX_PLANES || (exported.width & 1) ||
      (exported.height & 1) || exported.width < (unsigned)enc->codec->width ||
      exported.height < (unsigned)enc->codec->height) goto end;

  for (unsigned layer = 0; layer < 2; ++layer) {
    const uint32_t expected = ten_bit ?
        (layer ? MKTAG('G','R','3','2') : MKTAG('R','1','6',' ')) :
        (layer ? MKTAG('G','R','8','8') : MKTAG('R','8',' ',' '));
    if (exported.layers[layer].drm_format != expected ||
        exported.layers[layer].num_planes == 0 ||
        exported.layers[layer].num_planes > AV_DRM_MAX_PLANES) goto end;
    struct vibe_vaapi_plane *target = &out[layer];
    target->fourcc = expected;
    target->width = exported.width >> layer;
    target->height = exported.height >> layer;
    for (unsigned i = 0; i < exported.layers[layer].num_planes; ++i) {
      const unsigned object = exported.layers[layer].object_index[i];
      if (object >= exported.num_objects || !exported.layers[layer].pitch[i] ||
          exported.layers[layer].offset[i] >= exported.objects[object].size) goto end;
      if (i == 0) {
        target->modifier = exported.objects[object].drm_format_modifier;
      } else if (target->modifier != exported.objects[object].drm_format_modifier) {
        goto end;
      }
      const int fd = fcntl(exported.objects[object].fd, F_DUPFD_CLOEXEC, 0);
      if (fd < 0) {
        status = AVERROR(errno);
        goto end;
      }
      target->plane[target->planes++] = (struct vibe_dma_plane){fd,
          exported.layers[layer].pitch[i], exported.layers[layer].offset[i]};
    }
  }
  status = 0;

end:
  for (unsigned i = 0; i < exported.num_objects && i < AV_DRM_MAX_PLANES; ++i)
    close(exported.objects[i].fd);
  if (status) {
    for (unsigned layer = 0; layer < 2; ++layer) {
      for (unsigned i = 0; i < out[layer].planes; ++i) close(out[layer].plane[i].fd);
      out[layer].planes = 0;
    }
    av_frame_unref(enc->gpu);
  }
  return status;
}
#endif

static int vaapi_import(struct vibe_dma *dma, AVFrame *source,
                        const struct input_format *format, VASurfaceID *surface) {
  const AVDRMFrameDescriptor *drm = (const AVDRMFrameDescriptor *)source->data[0];
  VADRMPRIMESurfaceDescriptor descriptor = {
    .fourcc = format->va_fourcc, .width = source->width, .height = source->height,
    .num_objects = drm->nb_objects, .num_layers = 1,
  };
  for (int i = 0; i < drm->nb_objects; ++i) {
    if (drm->objects[i].size > UINT32_MAX) return VIBE_DMA_INCOMPATIBLE;
    descriptor.objects[i].fd = drm->objects[i].fd;
    descriptor.objects[i].size = drm->objects[i].size;
    descriptor.objects[i].drm_format_modifier = drm->objects[i].format_modifier;
  }
  descriptor.layers[0].drm_format = drm->layers[0].format;
  descriptor.layers[0].num_planes = drm->layers[0].nb_planes;
  for (int i = 0; i < drm->layers[0].nb_planes; ++i) {
    descriptor.layers[0].object_index[i] = drm->layers[0].planes[i].object_index;
    descriptor.layers[0].offset[i] = drm->layers[0].planes[i].offset;
    descriptor.layers[0].pitch[i] = drm->layers[0].planes[i].pitch;
  }
  VASurfaceAttrib attrs[] = {
    {VASurfaceAttribMemoryType, VA_SURFACE_ATTRIB_SETTABLE,
      {VAGenericValueTypeInteger, {.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2}}},
    {VASurfaceAttribExternalBufferDescriptor, VA_SURFACE_ATTRIB_SETTABLE,
      {VAGenericValueTypePointer, {.p = &descriptor}}},
  };
  return vaCreateSurfaces(dma->display, format->va_rt_format, source->width, source->height,
                          surface, 1, attrs, 2) == VA_STATUS_SUCCESS ? 0 : VIBE_DMA_INCOMPATIBLE;
}

static VAProcColorProperties vaapi_color(enum AVColorSpace matrix, enum AVColorPrimaries primaries,
    enum AVColorTransferCharacteristic transfer, enum AVColorRange range) {
  return (VAProcColorProperties) {
    .chroma_sample_location = VA_CHROMA_SITING_VERTICAL_CENTER | VA_CHROMA_SITING_HORIZONTAL_LEFT,
    .color_range = range == AVCOL_RANGE_JPEG ? VA_SOURCE_RANGE_FULL : VA_SOURCE_RANGE_REDUCED,
    .colour_primaries = primaries,
    .transfer_characteristics = transfer,
    .matrix_coefficients = matrix,
  };
}

static VARectangle vaapi_fit(const AVCodecContext *codec, const AVFrame *source) {
  unsigned width = codec->width;
  unsigned height = codec->height;
  const uint64_t horizontal = (uint64_t)source->width * height;
  const uint64_t vertical = (uint64_t)source->height * width;
  if (horizontal > vertical) height = (unsigned)(vertical / source->width) & ~1u;
  if (horizontal < vertical) width = (unsigned)(horizontal / source->height) & ~1u;
  if (width < 2) width = 2;
  if (height < 2) height = 2;
  return (VARectangle) {((codec->width - width) / 2) & ~1u,
                       ((codec->height - height) / 2) & ~1u, width, height};
}

static int vaapi_convert(struct vibe_encoder *enc, AVFrame *source,
                         const struct input_format *format, int *cleanup_status) {
  struct vibe_dma *dma = enc->dma;
  if (dma->va_source_lease) return AVERROR(EIO);
#ifdef __FreeBSD__
  if (enc->cpu->format != AV_PIX_FMT_NV12 && enc->cpu->format != AV_PIX_FMT_P010LE)
    return VIBE_DMA_INCOMPATIBLE;
#endif
  if (enc->codec->width > INT16_MAX || enc->codec->height > INT16_MAX)
    return VIBE_DMA_INCOMPATIBLE;
  VARectangle region = vaapi_fit(enc->codec, source);
  const int letterbox = region.width != enc->codec->width || region.height != enc->codec->height;
  int status = vaapi_start(dma, enc->codec);
  if (status) return status;
  if ((status = vaapi_import(dma, source, format, &dma->va_source))) return status;

  dma->va_source_lease = av_frame_clone(source);
  if (!dma->va_source_lease) {
    if (vaDestroySurfaces(dma->display, &dma->va_source, 1) != VA_STATUS_SUCCESS)
      *cleanup_status = AVERROR(EIO);
    return AVERROR(ENOMEM);
  }
  status = av_hwframe_get_buffer(enc->codec->hw_frames_ctx, enc->gpu, 0);
  if (status < 0) goto release;
  dma->va_output = (VASurfaceID)(uintptr_t)enc->gpu->data[3];
  VAProcPipelineParameterBuffer params = {
    .surface = dma->va_source,
    .surface_color_standard = VAProcColorStandardExplicit,
    .output_color_standard = VAProcColorStandardExplicit,
    .output_region = letterbox ? &region : NULL,
    .output_background_color = letterbox ? UINT32_C(0xff000000) : 0,
    .input_color_properties = vaapi_color(source->colorspace, source->color_primaries,
                                         source->color_trc, source->color_range),
    .output_color_properties = vaapi_color(enc->codec->colorspace, enc->codec->color_primaries,
                                         enc->codec->color_trc, enc->codec->color_range),
    .filter_flags = VA_FILTER_SCALING_FAST,
  };
  VABufferID pipeline;
  if (vaCreateBuffer(dma->display, dma->va_process, VAProcPipelineParameterBufferType,
                    sizeof(params), 1, &params, &pipeline) != VA_STATUS_SUCCESS) {
    status = VIBE_DMA_INCOMPATIBLE;
    goto release;
  }
  const VAStatus begin = vaBeginPicture(dma->display, dma->va_process, dma->va_output);
  if (begin == VA_STATUS_SUCCESS) {
    const VAStatus render = vaRenderPicture(dma->display, dma->va_process, &pipeline, 1);
    const VAStatus end = vaEndPicture(dma->display, dma->va_process);
    status = render == VA_STATUS_SUCCESS && end == VA_STATUS_SUCCESS ? 0 : VIBE_DMA_INCOMPATIBLE;
  } else {
    status = VIBE_DMA_INCOMPATIBLE;
  }
  if (vaDestroyBuffer(dma->display, pipeline) != VA_STATUS_SUCCESS) *cleanup_status = AVERROR(EIO);
  if (begin == VA_STATUS_SUCCESS && !vaapi_ready(dma)) {
    // Preserve the source and the exact destination in the retiring session.
    // No fallback may read or release this producer lease before completion.
    return AVERROR(EIO);
  }

release:
  if (vaapi_release_source(dma) < 0) *cleanup_status = AVERROR(EIO);
  return status;
}
#endif

int vibe_encoder_submit_dma(struct vibe_encoder *enc, const struct vibe_dma_input *input,
                             int64_t pts, int force_key, const struct vibe_hdr *hdr,
                             int *cleanup_status) {
  *cleanup_status = 0;
  if (vibe_encoder_has_deferred(enc)) return AVERROR(EBUSY);
  const struct input_format *format = describe_format(input->fourcc);
  if (!format || !enc->codec->hw_frames_ctx || !enc->codec->hw_device_ctx)
    return VIBE_DMA_INCOMPATIBLE;
  if (!enc->dma) {
    enc->dma = calloc(1, sizeof(*enc->dma));
    if (!enc->dma) return AVERROR(ENOMEM);
  }
#ifdef VIBE_FFMPEG_VAAPI_DMA
  if (enc->dma->va_source_lease) return AVERROR(EIO);
#endif
  AVFrame *source = av_frame_alloc();
  if (!source) return AVERROR(ENOMEM);
  int status = attach_drm_source(source, input, format);
  if (!status) {
    av_frame_unref(enc->gpu);
    switch (enc->codec->pix_fmt) {
#ifdef VIBE_FFMPEG_VAAPI_DMA
      case AV_PIX_FMT_VAAPI:
        status = vaapi_convert(enc, source, format, cleanup_status);
        break;
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
      case AV_PIX_FMT_VULKAN:
        if (!enc->dma->vulkan) enc->dma->vulkan = vibe_vulkan_dma_create();
        status = enc->dma->vulkan ? vibe_vulkan_dma_convert(enc->dma->vulkan, enc->codec, enc->gpu,
                   source, format->pixels) : AVERROR(ENOMEM);
        if (status == AVERROR(ENOTSUP)) status = VIBE_DMA_INCOMPATIBLE;
        break;
#endif
      default:
        status = VIBE_DMA_INCOMPATIBLE;
        break;
    }
  }
  av_frame_free(&source);
  return status ? status : vibe_submit_gpu(enc, pts, force_key, hdr);
}

int vibe_encoder_stop_dma(struct vibe_encoder *enc) {
  struct vibe_dma *dma = enc->dma;
  if (!dma) return 0;
  int status = 0;
#ifdef VIBE_FFMPEG_VAAPI_DMA
  if (dma->va_source_lease && !vaapi_ready(dma)) return VIBE_DMA_PENDING;
  status = vaapi_release_source(dma);
  if (dma->display) {
    if (dma->va_process != VA_INVALID_ID &&
        vaDestroyContext(dma->display, dma->va_process) != VA_STATUS_SUCCESS) status = AVERROR(EIO);
    if (dma->va_config != VA_INVALID_ID &&
        vaDestroyConfig(dma->display, dma->va_config) != VA_STATUS_SUCCESS) status = AVERROR(EIO);
  }
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
  vibe_vulkan_dma_free(dma->vulkan);
#endif
  free(dma);
  enc->dma = NULL;
  return status;
}

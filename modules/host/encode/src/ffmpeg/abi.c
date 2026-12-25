/* Header-backed AVFrame and AVCodecContext access for the Rust provider.
 * FFmpeg versions vary across the supported platforms, so public C structures
 * are accessed here instead of copying their layouts into Rust. */
#include <errno.h>
#include <limits.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <libavcodec/avcodec.h>
#include <libavutil/dict.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/intreadwrite.h>
#include <libavutil/mastering_display_metadata.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>
#include "abi.h"
#ifdef VIBE_FFMPEG_VAAPI_RC
#include "vaapi_rc.h"
#endif
#ifdef VIBE_FFMPEG_CUDA
#include <ffnvcodec/dynlink_cuda.h>
#include <libavutil/hwcontext_cuda.h>
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
#include "dmabuf_vulkan.h"
#endif
#ifdef _WIN32
#define COBJMACROS
#include <libavutil/hwcontext_d3d11va.h>
#endif
/* Android also defines __linux__. Match Rust's target_os = "linux" in
 * NativeSettings and keep DRM operations out of the Android bridge. */
#if defined(__linux__) && !defined(__ANDROID__)
#define VIBE_FFMPEG_LINUX 1
#endif
#ifdef VIBE_FFMPEG_LINUX
#include <linux/dma-buf.h>
#include <sys/ioctl.h>
#if defined(VIBE_FFMPEG_VAAPI_DMA)
#include <stdio.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <libavutil/hwcontext_drm.h>
#endif
#endif
#if defined(__FreeBSD__) && defined(VIBE_FFMPEG_VAAPI_DMA)
#include <fcntl.h>
#include <sys/stat.h>
#include <unistd.h>
#include <xf86drm.h>
#include <libavutil/hwcontext_drm.h>
#endif
#if defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VIBE_FFMPEG_VULKAN_DMA)
#include <time.h>
#endif
#ifdef __APPLE__
#include <CoreVideo/CoreVideo.h>
#endif

struct vibe_settings {
  int width, height, fps_num, fps_den;
  int64_t bitrate;
  int buffer_size, slices, refs, gop, low_delay;
  const char *format, *hardware_format, *device_type, *device;
  void *d3d11_device;
  int matrix, primaries, transfer, full;
#if defined(VIBE_FFMPEG_LINUX) || defined(__FreeBSD__)
  int dma_buf_input;
#endif
};

struct vibe_option { const char *key, *value; int required; };
struct vibe_packet { const uint8_t *data; int size; int64_t pts; int key; };
struct vibe_vaapi_policy;

#if (defined(VIBE_FFMPEG_LINUX) && defined(VIBE_FFMPEG_VAAPI_DMA)) || defined(__FreeBSD__)
static const char drm_render_prefix[] = "/dev/dri/renderD";
#endif

#ifdef __FreeBSD__
static int is_drm_render_path(const char *path) {
  if (!path || strncmp(path, drm_render_prefix, sizeof(drm_render_prefix) - 1) != 0)
    return 0;
  const char *suffix = path + sizeof(drm_render_prefix) - 1;
  return *suffix && !suffix[strspn(suffix, "0123456789")];
}

#ifdef VIBE_FFMPEG_VAAPI_DMA
static void release_drm_render_device(AVHWDeviceContext *device) {
  const AVDRMDeviceContext *drm = device->hwctx;
  close(drm->fd);
}

static int create_vaapi_render_device(AVBufferRef **result, const char *path) {
  const int fd = open(path, O_RDWR | O_CLOEXEC);
  if (fd < 0) return AVERROR(errno);

  struct stat opened, requested;
  int status = 0;
  if (fstat(fd, &opened) < 0 || stat(path, &requested) < 0)
    status = AVERROR(errno);
  else if (!S_ISCHR(opened.st_mode) || !S_ISCHR(requested.st_mode) ||
           opened.st_rdev != requested.st_rdev || drmGetNodeTypeFromFd(fd) != DRM_NODE_RENDER)
    status = AVERROR(ENODEV);
  if (status < 0) {
    close(fd);
    return status;
  }

  AVBufferRef *render = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_DRM);
  if (!render) {
    close(fd);
    return AVERROR(ENOMEM);
  }
  AVHWDeviceContext *device = (AVHWDeviceContext *)render->data;
  AVDRMDeviceContext *drm = device->hwctx;
  drm->fd = fd;
  device->free = release_drm_render_device;
  status = av_hwdevice_ctx_init(render);
  // VA-API derives a display from this exact render fd. FFmpeg retains the
  // DRM ancestor for the lifetime of the derived device.
  if (status >= 0) status = av_hwdevice_ctx_create_derived(result, AV_HWDEVICE_TYPE_VAAPI, render, 0);
  av_buffer_unref(&render);
  return status;
}
#endif
#endif

#if defined(VIBE_FFMPEG_LINUX) && defined(VIBE_FFMPEG_VAAPI_DMA)
static int drm_render_identity(const AVBufferRef *device, uint32_t *node_major,
                               uint32_t *node_minor) {
  if (!device) return AVERROR(ENODEV);
  const AVHWDeviceContext *context = (const AVHWDeviceContext *)device->data;
  if (context->type != AV_HWDEVICE_TYPE_DRM) return AVERROR(EINVAL);
  const AVDRMDeviceContext *drm = context->hwctx;
  struct stat node;
  if (fstat(drm->fd, &node) < 0) return AVERROR(errno);
  if (!S_ISCHR(node.st_mode) || major(node.st_rdev) != 226 || minor(node.st_rdev) < 128)
    return AVERROR(ENODEV);
  *node_major = major(node.st_rdev);
  *node_minor = minor(node.st_rdev);
  return 0;
}

static int create_vaapi_render_device(AVBufferRef **result, const char *path) {
  AVBufferRef *render = NULL;
  int status = av_hwdevice_ctx_create(&render, AV_HWDEVICE_TYPE_DRM, path, NULL, 0);
  uint32_t node_major, node_minor;
  if (status >= 0) status = drm_render_identity(render, &node_major, &node_minor);
  if (status >= 0) {
    char expected[sizeof(drm_render_prefix) + 10];
    snprintf(expected, sizeof(expected), "%s%u", drm_render_prefix, node_minor);
    if (strcmp(expected, path) != 0) status = AVERROR(ENODEV);
  }
  // FFmpeg's VA-API DRM derivation passes the retained render fd to
  // vaGetDisplayDRM and keeps its source device as an ancestor.
  if (status >= 0) status = av_hwdevice_ctx_create_derived(result, AV_HWDEVICE_TYPE_VAAPI, render, 0);
  av_buffer_unref(&render);
  return status;
}
#endif

static int create_device(AVBufferRef **result, enum AVHWDeviceType type,
                         const struct vibe_settings *settings) {
#ifdef _WIN32
  if (settings->d3d11_device) {
    AVBufferRef *reference = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);
    if (!reference) return AVERROR(ENOMEM);
    AVHWDeviceContext *device_context = (AVHWDeviceContext *)reference->data;
    AVD3D11VADeviceContext *d3d11 = device_context->hwctx;
    d3d11->device = (ID3D11Device *)settings->d3d11_device;
    ID3D11Device_AddRef(d3d11->device);
    int status = av_hwdevice_ctx_init(reference);
    if (status >= 0 && type != AV_HWDEVICE_TYPE_D3D11VA)
      status = av_hwdevice_ctx_create_derived(result, type, reference, 0);
    else if (status >= 0) {
      *result = reference;
      return 0;
    }
    av_buffer_unref(&reference);
    return status;
  }
#endif
#ifdef __FreeBSD__
  if (type == AV_HWDEVICE_TYPE_CUDA) {
    AVDictionary *options = NULL;
    int status = av_dict_set(&options, "primary_ctx", "1", 0);
    if (status >= 0) status = av_hwdevice_ctx_create(result, type, settings->device, options, 0);
    av_dict_free(&options);
    return status;
  }
  if (type == AV_HWDEVICE_TYPE_VAAPI && settings->dma_buf_input) {
#ifdef VIBE_FFMPEG_VAAPI_DMA
    if (!is_drm_render_path(settings->device)) return AVERROR(EINVAL);
    return create_vaapi_render_device(result, settings->device);
#else
    return AVERROR(ENOSYS);
#endif
  }
#endif
#if defined(VIBE_FFMPEG_LINUX) && defined(VIBE_FFMPEG_VAAPI_DMA)
  if (type == AV_HWDEVICE_TYPE_VAAPI && settings->dma_buf_input && settings->device &&
      strncmp(settings->device, drm_render_prefix, sizeof(drm_render_prefix) - 1) == 0) {
    const char *suffix = settings->device + sizeof(drm_render_prefix) - 1;
    if (!*suffix || suffix[strspn(suffix, "0123456789")]) return AVERROR(EINVAL);
    return create_vaapi_render_device(result, settings->device);
  }
#endif
  if (type == AV_HWDEVICE_TYPE_VULKAN && settings->device && settings->device[0] == '/') {
#ifdef __FreeBSD__
    if (!is_drm_render_path(settings->device)) return AVERROR(EINVAL);
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
    AVBufferRef *render = NULL;
    int status = av_hwdevice_ctx_create(&render, AV_HWDEVICE_TYPE_DRM, settings->device, NULL, 0);
    if (status >= 0) status = av_hwdevice_ctx_create_derived(result, type, render, 0);
    if (status >= 0) {
      status = vibe_vulkan_verify_render_node(*result, render);
      if (status < 0) av_buffer_unref(result);
    }
    av_buffer_unref(&render);
    return status;
#else
    // Derivation alone can match the PCI product ID of a different GPU. An
    // explicit render-node request requires proof of the device identity.
    return AVERROR(ENOSYS);
#endif
  }
  return av_hwdevice_ctx_create(result, type, settings->device, NULL, 0);
}

int vibe_has_codec(const char *name) { return avcodec_find_encoder_by_name(name) != NULL; }

void vibe_encoder_free(struct vibe_encoder *enc) {
  if (!enc) return;
#if defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VIBE_FFMPEG_VULKAN_DMA)
  // The provider's supervised owner thread may continue retiring after the
  // caller's deadline. It must not release capture storage while DMA is pending.
  const struct timespec pause = {0, 20000000};
  while (vibe_encoder_stop_dma(enc) == VIBE_DMA_PENDING) nanosleep(&pause, NULL);
#endif
  sws_freeContext(enc->scale);
  av_packet_free(&enc->packet);
  av_frame_free(&enc->gpu);
  av_frame_free(&enc->cpu);
  av_frame_free(&enc->scaled);
  av_frame_free(&enc->source);
  avcodec_free_context(&enc->codec);
  free(enc);
}

int vibe_encoder_open(struct vibe_encoder **result, const char *name,
                      const struct vibe_settings *settings,
                      const struct vibe_option *params, size_t param_count,
                      const struct vibe_vaapi_policy *policy, int *codec_open_failed
#ifdef _WIN32
                      , int *amf_main10_compatibility
#endif
                      ) {
  const AVCodec *implementation = avcodec_find_encoder_by_name(name);
  if (!implementation) return AVERROR_ENCODER_NOT_FOUND;
  struct vibe_encoder *enc = calloc(1, sizeof(*enc));
  if (!enc) return AVERROR(ENOMEM);
  AVCodecContext *codec = enc->codec = avcodec_alloc_context3(implementation);
  enc->source = av_frame_alloc();
  enc->scaled = av_frame_alloc();
  enc->cpu = av_frame_alloc();
  enc->gpu = av_frame_alloc();
  enc->packet = av_packet_alloc();
  AVDictionary *options = NULL;
  int status = AVERROR(ENOMEM);
  if (!codec || !enc->source || !enc->scaled || !enc->cpu || !enc->gpu || !enc->packet) goto fail;

  codec->width = settings->width;
  codec->height = settings->height;
  codec->framerate = (AVRational){settings->fps_num, settings->fps_den};
  codec->time_base = av_inv_q(codec->framerate);
  codec->sample_aspect_ratio = (AVRational){1, 1};
  codec->pix_fmt = av_get_pix_fmt(settings->format);
  codec->bit_rate = codec->rc_max_rate = codec->rc_min_rate = settings->bitrate;
  codec->rc_buffer_size = settings->buffer_size;
  codec->slices = settings->slices;
  if (settings->refs) codec->refs = settings->refs;
  codec->gop_size = settings->gop;
  codec->keyint_min = settings->gop;
  codec->max_b_frames = 0;
  codec->flags |= AV_CODEC_FLAG_CLOSED_GOP;
  if (settings->low_delay) codec->flags |= AV_CODEC_FLAG_LOW_DELAY;
  codec->flags2 |= AV_CODEC_FLAG2_FAST;
  codec->thread_type = FF_THREAD_SLICE;
  codec->thread_count = settings->slices;
  codec->color_range = settings->full ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
  codec->colorspace = settings->matrix;
  codec->color_primaries = settings->primaries;
  codec->color_trc = settings->transfer;
  codec->chroma_sample_location = AVCHROMA_LOC_LEFT;

  enc->cpu->format = codec->pix_fmt;
  enc->cpu->width = codec->width;
  enc->cpu->height = codec->height;
  enc->cpu->color_range = codec->color_range;
  enc->cpu->colorspace = codec->colorspace;
  enc->cpu->color_primaries = codec->color_primaries;
  enc->cpu->color_trc = codec->color_trc;
  enc->cpu->chroma_location = codec->chroma_sample_location;
  status = av_frame_get_buffer(enc->cpu, 64);
  if (status < 0) goto fail;

  if (settings->device_type) {
    enum AVHWDeviceType type = av_hwdevice_find_type_by_name(settings->device_type);
    if (type == AV_HWDEVICE_TYPE_QSV) {
      // A distinct average and peak select the driver's VBR path as in Canary.
      codec->bit_rate = codec->rc_max_rate - 1;
      codec->rc_min_rate = 0;
      codec->strict_std_compliance = FF_COMPLIANCE_UNOFFICIAL;
    }
    status = create_device(&codec->hw_device_ctx, type, settings);
    if (status < 0) goto fail;
    if (settings->hardware_format) {
      codec->pix_fmt = av_get_pix_fmt(settings->hardware_format);
      codec->hw_frames_ctx = av_hwframe_ctx_alloc(codec->hw_device_ctx);
      if (!codec->hw_frames_ctx) { status = AVERROR(ENOMEM); goto fail; }
      AVHWFramesContext *frames = (AVHWFramesContext *)codec->hw_frames_ctx->data;
      frames->format = codec->pix_fmt;
      frames->sw_format = enc->cpu->format;
      frames->width = codec->width;
      frames->height = codec->height;
      if (type == AV_HWDEVICE_TYPE_QSV) frames->initial_pool_size = 8;
      status = av_hwframe_ctx_init(codec->hw_frames_ctx);
      if (status < 0) goto fail;
    }
  }
  for (size_t i = 0; i < param_count; ++i) {
    status = av_dict_set(&options, params[i].key, params[i].value, 0);
    if (status < 0) goto fail;
  }
#ifdef VIBE_FFMPEG_VAAPI_RC
  int vaapi_configured = 0;
  if (policy) {
    status = vibe_vaapi_configure(codec, enc->cpu->format, &options, policy);
    if (status < 0) goto fail;
    vaapi_configured = status;
  }
#else
  (void)policy;
#endif
#ifdef VIBE_FFMPEG_AMF_MAIN10
  status = vibe_amf_main10_open(codec, implementation, &options, amf_main10_compatibility);
#else
#ifdef _WIN32
  (void)amf_main10_compatibility;
#endif
  status = avcodec_open2(codec, implementation, &options);
#endif
  if (status < 0) {
    *codec_open_failed = status != AVERROR(ENOMEM);
    goto fail;
  }
#ifdef VIBE_FFMPEG_VAAPI_RC
  if (vaapi_configured && (av_dict_get(options, "rc_mode", NULL, 0) ||
                          av_dict_get(options, "low_power", NULL, 0))) {
    status = AVERROR_OPTION_NOT_FOUND;
    goto fail;
  }
#endif
  for (size_t i = 0; i < param_count; ++i) {
    if (params[i].required && av_dict_get(options, params[i].key, NULL, 0)) {
      status = AVERROR_OPTION_NOT_FOUND;
      goto fail;
    }
  }
  av_dict_free(&options);
  *result = enc;
  return 0;

fail:
  av_dict_free(&options);
  vibe_encoder_free(enc);
  return status;
}

static int set_hdr(AVFrame *frame, const struct vibe_hdr *hdr) {
  av_frame_remove_side_data(frame, AV_FRAME_DATA_MASTERING_DISPLAY_METADATA);
  av_frame_remove_side_data(frame, AV_FRAME_DATA_CONTENT_LIGHT_LEVEL);
  if (!hdr) return 0;
  AVMasteringDisplayMetadata *display = av_mastering_display_metadata_create_side_data(frame);
  AVContentLightMetadata *light = av_content_light_metadata_create_side_data(frame);
  if (!display || !light) return AVERROR(ENOMEM);
  const uint32_t *const rgb[3] = {hdr->red, hdr->green, hdr->blue};
  for (int i = 0; i < 3; ++i) {
    for (int j = 0; j < 2; ++j)
      display->display_primaries[i][j] = (AVRational){rgb[i][j], 50000};
  }
  for (int j = 0; j < 2; ++j)
    display->white_point[j] = (AVRational){hdr->white[j], 50000};
  display->max_luminance = (AVRational){hdr->max_luminance, 10000};
  display->min_luminance = (AVRational){hdr->min_luminance, 10000};
  display->has_primaries = display->has_luminance = 1;
  light->MaxCLL = hdr->max_cll;
  light->MaxFALL = hdr->max_fall;
  return 0;
}

static int input_result(int status) {
  return status == AVERROR(EAGAIN) ? 1 : status == AVERROR_EOF ? 2 : status;
}

int vibe_encoder_has_deferred(const struct vibe_encoder *enc) {
  return enc->deferred != NULL;
}

static int submit_prepared(struct vibe_encoder *enc, AVFrame *frame) {
  if (enc->deferred) return AVERROR(EBUSY);
  int status = avcodec_send_frame(enc->codec, frame);
  if (status != AVERROR(EAGAIN)) return input_result(status);
  // Capture reads are complete. Keep the converted frame in its existing
  // storage; subsequent submitters must check this slot before any read.
  enc->deferred = frame;
  return 0;
}

static int retry_deferred(struct vibe_encoder *enc) {
  if (enc->deferred_error) return enc->deferred_error;
  if (!enc->deferred) return 0;
  int status = avcodec_send_frame(enc->codec, enc->deferred);
  if (status == 0) enc->deferred = NULL;
  else if (status != AVERROR(EAGAIN))
    enc->deferred_error = status == AVERROR_EOF ? AVERROR(EPIPE) : status;
  return enc->deferred_error ? enc->deferred_error : status;
}

int vibe_submit_gpu(struct vibe_encoder *enc, int64_t pts, int force_key,
                    const struct vibe_hdr *hdr) {
  if (enc->deferred) return AVERROR(EBUSY);
  AVFrame *frame = enc->gpu;
  frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
  frame->pts = pts;
  frame->color_range = enc->codec->color_range;
  frame->colorspace = enc->codec->colorspace;
  frame->color_primaries = enc->codec->color_primaries;
  frame->color_trc = enc->codec->color_trc;
  frame->chroma_location = enc->codec->chroma_sample_location;
  frame->sample_aspect_ratio = enc->codec->sample_aspect_ratio;
  int status = set_hdr(frame, hdr);
  return status < 0 ? status : submit_prepared(enc, frame);
}

#ifdef VIBE_FFMPEG_CUDA
struct vibe_cuda_output {
  CUcontext context;
  uint64_t planes[2];
  size_t pitches[2];
};

int vibe_encoder_prepare_cuda(struct vibe_encoder *enc, struct vibe_cuda_output *output) {
  if (enc->deferred) return AVERROR(EBUSY);
  AVBufferRef *reference = enc->codec->hw_frames_ctx;
  if (!reference) return AVERROR(ENOSYS);
  const AVHWFramesContext *frames = (const AVHWFramesContext *)reference->data;
  if (frames->format != AV_PIX_FMT_CUDA || frames->device_ctx->type != AV_HWDEVICE_TYPE_CUDA ||
      (frames->sw_format != AV_PIX_FMT_NV12 && frames->sw_format != AV_PIX_FMT_P010LE))
    return AVERROR(ENOSYS);
  const AVCUDADeviceContext *device = frames->device_ctx->hwctx;
  if (!device || !device->cuda_ctx) return AVERROR(EINVAL);

  // An accepted AVFrame is referenced independently by libavcodec. Request a
  // writable pool entry for each conversion while that frame may be in flight.
  av_frame_unref(enc->gpu);
  int status = av_hwframe_get_buffer(reference, enc->gpu, 0);
  if (status < 0) return status;
  const int row_bytes = frames->width * (frames->sw_format == AV_PIX_FMT_NV12 ? 1 : 2);
  if (!enc->gpu->data[0] || !enc->gpu->data[1] ||
      enc->gpu->linesize[0] < row_bytes || enc->gpu->linesize[1] < row_bytes)
    return AVERROR(EINVAL);
  output->context = device->cuda_ctx;
  for (int i = 0; i < 2; ++i) {
    output->planes[i] = (uint64_t)(uintptr_t)enc->gpu->data[i];
    output->pitches[i] = (size_t)enc->gpu->linesize[i];
  }
  return 0;
}
#endif

static int resize_frame(AVFrame *frame, int width, int height, enum AVPixelFormat format) {
  if (frame->data[0] && frame->format == format && frame->width == width && frame->height == height)
    return 0;
  av_frame_unref(frame);
  frame->format = format;
  frame->width = width;
  frame->height = height;
  return av_frame_get_buffer(frame, 64);
}

static int copy_centered(AVFrame *frame, AVFrame *scaled) {
  ptrdiff_t linesize[4] = {frame->linesize[0], frame->linesize[1], frame->linesize[2], frame->linesize[3]};
  int status = av_image_fill_black(frame->data, linesize, frame->format, frame->color_range, frame->width, frame->height);
  if (status < 0) return status;
  const AVPixFmtDescriptor *format = av_pix_fmt_desc_get(frame->format);
  int max_steps[4];
  av_image_fill_max_pixsteps(max_steps, NULL, format);
  int x = ((frame->width - scaled->width) / 2) & ~((1 << format->log2_chroma_w) - 1);
  int y = ((frame->height - scaled->height) / 2) & ~((1 << format->log2_chroma_h) - 1);
  uint8_t *destination[4] = {0};
  for (int i = 0; i < av_pix_fmt_count_planes(frame->format); ++i) {
    const int shift_x = i ? format->log2_chroma_w : 0;
    const int shift_y = i ? format->log2_chroma_h : 0;
    destination[i] = frame->data[i] + (x >> shift_x) * max_steps[i] + (y >> shift_y) * linesize[i];
  }
  av_image_copy(destination, frame->linesize, (const uint8_t *const *)scaled->data,
                scaled->linesize, scaled->format, scaled->width, scaled->height);
  return 0;
}

int vibe_encoder_submit(struct vibe_encoder *enc, const uint8_t *const data[4],
                        const int strides[4], const char *format,
                        int input_full, int input_matrix, int width, int height,
                        int64_t pts, int force_key, const struct vibe_hdr *hdr) {
  if (enc->deferred) return 1;
  AVFrame *frame = enc->cpu;
  enum AVPixelFormat source = av_get_pix_fmt(format);
  if (source == AV_PIX_FMT_NONE) return AVERROR(EINVAL);
  AVFrame *padded = enc->source;
  int status = resize_frame(padded, width, height, source);
  if (status < 0) return status;
  // FFmpeg filters may inspect padding past the last visible source row.
  av_image_copy(padded->data, padded->linesize, data, strides, source, width, height);
  status = av_frame_make_writable(frame);
  if (status < 0) return status;
  int fit_width = frame->width;
  int fit_height = frame->height;
  int64_t horizontal = (int64_t)width * frame->height;
  int64_t vertical = (int64_t)height * frame->width;
  if (horizontal > vertical) fit_height = (int)(vertical / width);
  if (horizontal < vertical) fit_width = (int)(horizontal / height);
  AVFrame *target = frame;
  if (fit_width != frame->width || fit_height != frame->height) {
    const AVPixFmtDescriptor *format = av_pix_fmt_desc_get(frame->format);
    const int block_w = 1 << format->log2_chroma_w;
    const int block_h = 1 << format->log2_chroma_h;
    fit_width = FFMAX(block_w, fit_width & ~(block_w - 1));
    fit_height = FFMAX(block_h, fit_height & ~(block_h - 1));
    status = resize_frame(enc->scaled, fit_width, fit_height, frame->format);
    if (status < 0) return status;
    target = enc->scaled;
  }
  enc->scale = sws_getCachedContext(enc->scale, width, height, source,
      target->width, target->height, target->format,
      SWS_BILINEAR | SWS_ACCURATE_RND | SWS_FULL_CHR_H_INT, NULL, NULL, NULL);
  if (!enc->scale) return AVERROR(ENOMEM);
  const AVPixFmtDescriptor *source_description = av_pix_fmt_desc_get(source);
  int full = (source_description->flags & AV_PIX_FMT_FLAG_RGB) || input_full;
  status = sws_setColorspaceDetails(enc->scale, sws_getCoefficients(input_matrix), full,
      sws_getCoefficients(enc->codec->colorspace), frame->color_range == AVCOL_RANGE_JPEG,
      0, 1 << 16, 1 << 16);
  if (status < 0) return status;
  status = sws_scale(enc->scale, (const uint8_t *const *)padded->data,
                     padded->linesize, 0, height, target->data, target->linesize);
  if (status != target->height) return status < 0 ? status : AVERROR(EINVAL);
  if (target != frame) {
    status = copy_centered(frame, target);
    if (status < 0) return status;
  }
  frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
  frame->pts = pts;
  status = set_hdr(frame, hdr);
  if (status < 0) return status;

  if (enc->codec->hw_frames_ctx) {
    av_frame_unref(enc->gpu);
    status = av_hwframe_get_buffer(enc->codec->hw_frames_ctx, enc->gpu, 0);
    if (status < 0) return status;
    status = av_hwframe_transfer_data(enc->gpu, frame, 0);
    if (status < 0) return status;
    status = av_frame_copy_props(enc->gpu, frame);
    if (status < 0) return status;
    frame = enc->gpu;
  }
  return submit_prepared(enc, frame);
}

int vibe_encoder_flush(struct vibe_encoder *enc) {
  int status = retry_deferred(enc);
  if (status < 0) return input_result(status);
  return input_result(avcodec_send_frame(enc->codec, NULL));
}

int vibe_encoder_retire_svt(struct vibe_encoder *enc) {
  // Retirement can abandon staged input. FFmpeg has to receive after sending
  // NULL to deliver EOS to SVT. Discard output without copying it into Rust.
  int status = avcodec_send_frame(enc->codec, NULL);
  if (status < 0 && status != AVERROR(EAGAIN) && status != AVERROR_EOF) return status;
  av_packet_unref(enc->packet);
  status = avcodec_receive_packet(enc->codec, enc->packet);
  av_packet_unref(enc->packet);
  if (status == AVERROR_EOF) return 0;
  return status == 0 || status == AVERROR(EAGAIN) ? 1 : status;
}

#ifdef __APPLE__
int vibe_encoder_submit_cv(struct vibe_encoder *enc, uintptr_t handle,
                           void *lease, void (*release)(void *, uint8_t *),
                           int64_t pts, int force_key, const struct vibe_hdr *hdr) {
  CVPixelBufferRef buffer = (CVPixelBufferRef)handle;
  if (enc->deferred) {
    release(lease, (uint8_t *)buffer);
    return 1;
  }
  AVFrame *frame = enc->gpu;
  av_frame_unref(frame);
  // The SDK's lease, including any producer-owned release action, is held by
  // the same AVBuffer references that the VideoToolbox encoder keeps alive.
  frame->buf[0] = av_buffer_create((uint8_t *)buffer, 1, release, lease,
                                   AV_BUFFER_FLAG_READONLY);
  if (!frame->buf[0]) {
    release(lease, (uint8_t *)buffer);
    return AVERROR(ENOMEM);
  }
  const OSType format = CVPixelBufferGetPixelFormatType(buffer);
  const int full = enc->codec->color_range == AVCOL_RANGE_JPEG;
  const OSType expected = enc->cpu->format == AV_PIX_FMT_NV12 ?
      (full ? kCVPixelFormatType_420YpCbCr8BiPlanarFullRange : kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange) :
      (full ? kCVPixelFormatType_420YpCbCr10BiPlanarFullRange : kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange);
  if (CVPixelBufferGetWidth(buffer) != (size_t)enc->codec->width ||
      CVPixelBufferGetHeight(buffer) != (size_t)enc->codec->height || format != expected) {
    av_frame_unref(frame);
    return AVERROR(EINVAL);
  }
  frame->format = enc->codec->pix_fmt;
  frame->width = enc->codec->width;
  frame->height = enc->codec->height;
  frame->data[3] = (uint8_t *)buffer;
  int status = av_frame_copy_props(frame, enc->cpu);
  if (status >= 0) {
    frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
    frame->pts = pts;
    status = set_hdr(frame, hdr);
  }
  if (status >= 0) status = avcodec_send_frame(enc->codec, frame);
  av_frame_unref(frame);
  return input_result(status);
}
#endif

#ifdef _WIN32
int vibe_encoder_qualify_d3d11(struct vibe_encoder *enc, void *texture) {
  AVCodecContext *codec = enc->codec;
  if (!texture || !codec->hw_frames_ctx) return AVERROR(EINVAL);
  if (codec->pix_fmt == AV_PIX_FMT_D3D11) return 0;
  if (codec->pix_fmt != AV_PIX_FMT_QSV) return AVERROR(ENOSYS);
  AVFrame *frame = av_frame_alloc();
  if (!frame) return AVERROR(ENOMEM);
  int status = vibe_qsv_d3d11_pool_frame(codec, texture, frame, 0);
  av_frame_free(&frame);
  return status;
}

int vibe_encoder_submit_d3d11(struct vibe_encoder *enc, void *texture, void *owner,
                             void (*release)(void *, uint8_t *), int64_t pts,
                             int force_key, const struct vibe_hdr *hdr) {
  AVCodecContext *codec = enc->codec;
  AVFrame *frame = NULL;
  int status = AVERROR(EINVAL);
  if (enc->deferred) {
    status = AVERROR(EAGAIN);
    goto fail;
  }
  if (!texture || !codec->hw_frames_ctx) goto fail;
  status = AVERROR(ENOMEM);
  frame = av_frame_alloc();
  if (!frame) goto fail;
  if (codec->pix_fmt == AV_PIX_FMT_QSV) {
    status = vibe_qsv_d3d11_pool_frame(codec, texture, frame, 1);
    if (status < 0) goto fail;
  } else if (codec->pix_fmt == AV_PIX_FMT_D3D11) {
    frame->buf[0] = av_buffer_create(texture, 1, release, owner, AV_BUFFER_FLAG_READONLY);
    if (!frame->buf[0]) goto fail;
    owner = NULL; /* The AVBuffer now releases the COM owner on all paths. */
    frame->hw_frames_ctx = av_buffer_ref(codec->hw_frames_ctx);
    if (!frame->hw_frames_ctx) goto fail;
    frame->data[0] = texture;
    frame->data[1] = NULL; /* The independent conversion output has one subresource. */
    frame->format = AV_PIX_FMT_D3D11;
  } else {
    status = AVERROR(ENOSYS);
    goto fail;
  }
  frame->width = codec->width;
  frame->height = codec->height;
  frame->pts = pts;
  frame->pict_type = force_key ? AV_PICTURE_TYPE_I : AV_PICTURE_TYPE_NONE;
  if (force_key) frame->flags |= AV_FRAME_FLAG_KEY;
  frame->color_range = codec->color_range;
  frame->colorspace = codec->colorspace;
  frame->color_primaries = codec->color_primaries;
  frame->color_trc = codec->color_trc;
  frame->chroma_location = codec->chroma_sample_location;
  frame->sample_aspect_ratio = codec->sample_aspect_ratio;
  status = set_hdr(frame, hdr);
  if (status >= 0) status = avcodec_send_frame(codec, frame);

fail:
  av_frame_free(&frame);
  if (owner) release(owner, NULL);
  return input_result(status);
}
#endif

int vibe_encoder_poll(struct vibe_encoder *enc, struct vibe_packet *out) {
  if (enc->deferred_error) return enc->deferred_error;
  av_packet_unref(enc->packet);
  int status = avcodec_receive_packet(enc->codec, enc->packet);
  if (enc->deferred) {
    int submitted = retry_deferred(enc);
    // Preserve a ready packet even if the next submission failed. Its error
    // will be reported on the next poll or drain before any more input is read.
    if (status < 0 && enc->deferred_error) return enc->deferred_error;
    if (status == AVERROR(EAGAIN) && submitted == 0)
      status = avcodec_receive_packet(enc->codec, enc->packet);
  }
  if (status < 0) return input_result(status);
  if (enc->packet->size <= 0) return AVERROR_INVALIDDATA;
  *out = (struct vibe_packet){enc->packet->data, enc->packet->size, enc->packet->pts,
                             !!(enc->packet->flags & AV_PKT_FLAG_KEY)};
  return 0;
}

struct vibe_probe_video {
  int width, height, depth, chroma_shift, matrix, primaries, transfer, full;
  int diffuse, highlight;
};

static int decode_probe(enum AVCodecID codec, int profile, const struct vibe_probe_video *expected,
                        const uint8_t *data, int size) {
  const AVCodec *decoder = avcodec_find_decoder(codec);
  if (!decoder) return 0;
  AVCodecContext *context = avcodec_alloc_context3(decoder);
  AVPacket *packet = av_packet_alloc();
  AVFrame *frame = av_frame_alloc();
  int usable = 0;
  // A decoder can return a concealed frame with the requested format. Probe
  // qualification requires a clean picture from the independently decoded packet.
  if (context) context->err_recognition = AV_EF_BITSTREAM | AV_EF_BUFFER | AV_EF_EXPLODE;
  if (context && packet && frame && avcodec_open2(context, decoder, NULL) >= 0 &&
      av_new_packet(packet, size) >= 0) {
    memcpy(packet->data, data, size);
    if (avcodec_send_packet(context, packet) >= 0 && avcodec_send_packet(context, NULL) >= 0 &&
        avcodec_receive_frame(context, frame) >= 0) {
      const AVPixFmtDescriptor *format = av_pix_fmt_desc_get(frame->format);
      enum AVColorRange range = expected->full ? AVCOL_RANGE_JPEG : AVCOL_RANGE_MPEG;
      usable = !(frame->flags & AV_FRAME_FLAG_CORRUPT) && frame->decode_error_flags == 0 &&
               (profile < 0 || context->profile == profile) &&
               format && frame->width == expected->width &&
               frame->height == expected->height &&
               format->nb_components == 3 && !(format->flags & AV_PIX_FMT_FLAG_RGB) &&
               format->comp[0].depth == expected->depth &&
               format->log2_chroma_w == expected->chroma_shift &&
               format->log2_chroma_h == expected->chroma_shift &&
               (frame->color_range == range ||
                (frame->color_range == AVCOL_RANGE_UNSPECIFIED && range == AVCOL_RANGE_MPEG)) &&
               frame->colorspace == (enum AVColorSpace)expected->matrix &&
               frame->color_primaries == (enum AVColorPrimaries)expected->primaries &&
               frame->color_trc == (enum AVColorTransferCharacteristic)expected->transfer;
      if (usable && expected->highlight) {
        const AVComponentDescriptor *luma = &format->comp[0];
        const uint8_t *row = frame->data[luma->plane] +
                            (ptrdiff_t)(frame->height / 2) * frame->linesize[luma->plane];
        const uint8_t *low = row + luma->offset + (frame->width / 4) * luma->step;
        const uint8_t *high = row + luma->offset + (frame->width * 3 / 4) * luma->step;
        const int diffuse = (AV_RL16(low) >> luma->shift) & 1023;
        const int highlight = (AV_RL16(high) >> luma->shift) & 1023;
        usable = !(format->flags & AV_PIX_FMT_FLAG_BE) &&
                 abs(diffuse - expected->diffuse) <= 20 &&
                 abs(highlight - expected->highlight) <= 20;
      }
    }
  }
  av_frame_free(&frame);
  av_packet_free(&packet);
  avcodec_free_context(&context);
  return usable;
}

int vibe_encoder_decode_probe(const struct vibe_encoder *enc, const uint8_t *data, int size) {
  // The software frame retains the negotiated values from before codec open.
  const AVFrame *frame = enc->cpu;
  const AVPixFmtDescriptor *format = av_pix_fmt_desc_get(frame->format);
  if (!format) return 0;
  const struct vibe_probe_video expected = {
      frame->width, frame->height, format->comp[0].depth, format->log2_chroma_w,
      frame->colorspace, frame->color_primaries, frame->color_trc,
      frame->color_range == AVCOL_RANGE_JPEG, 0, 0,
  };
  return decode_probe(enc->codec->codec_id, -1, &expected, data, size);
}

#ifdef _WIN32
int vibe_windows_decode_probe(int codec, const struct vibe_probe_video *expected,
                              const uint8_t *data, int size) {
  if (codec == 0) {
    int profile = expected->chroma_shift == 0 ? AV_PROFILE_HEVC_REXT :
        expected->depth == 10 ? AV_PROFILE_HEVC_MAIN_10 : AV_PROFILE_HEVC_MAIN;
    return decode_probe(AV_CODEC_ID_HEVC, profile, expected, data, size);
  }
  if (codec == 1) return decode_probe(AV_CODEC_ID_AV1,
      expected->chroma_shift == 0 ? AV_PROFILE_AV1_HIGH : AV_PROFILE_AV1_MAIN, expected, data, size);
  return 0;
}
#endif

#ifdef VIBE_FFMPEG_LINUX
int vibe_encoder_probe_render_node(const struct vibe_encoder *enc, uint32_t *node_major,
                                   uint32_t *node_minor) {
#if defined(VIBE_FFMPEG_VAAPI_DMA) || defined(VIBE_FFMPEG_VULKAN_DMA)
  if (!enc || !enc->codec || !enc->codec->hw_frames_ctx) return AVERROR(ENOTSUP);
  const AVHWFramesContext *frames = (const AVHWFramesContext *)enc->codec->hw_frames_ctx->data;
  if (!frames->device_ref || !frames->device_ctx) return AVERROR(ENODEV);
#ifdef VIBE_FFMPEG_VAAPI_DMA
  if (frames->device_ctx->type == AV_HWDEVICE_TYPE_VAAPI) {
    AVBufferRef *render = NULL;
    int status = av_hwdevice_ctx_create_derived(&render, AV_HWDEVICE_TYPE_DRM,
                                                frames->device_ref, 0);
    if (status >= 0) status = drm_render_identity(render, node_major, node_minor);
    av_buffer_unref(&render);
    return status;
  }
#endif
#ifdef VIBE_FFMPEG_VULKAN_DMA
  if (frames->device_ctx->type == AV_HWDEVICE_TYPE_VULKAN)
    return vibe_vulkan_probe_render_node(frames->device_ref, node_major, node_minor);
#endif
#else
  (void)enc;
  (void)node_major;
  (void)node_minor;
#endif
  return AVERROR(ENOTSUP);
}

int vibe_dmabuf_sync(int fd, int end) {
  struct dma_buf_sync sync = {.flags = DMA_BUF_SYNC_READ | (end ? DMA_BUF_SYNC_END : DMA_BUF_SYNC_START)};
  return ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync);
}
#endif

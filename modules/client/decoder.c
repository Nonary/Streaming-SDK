// FFmpeg owns codec layouts and hardware surfaces. Only canonical planar pixels
// and scoped output-frame lease counts cross the ABI.
#ifdef _WIN32
#include <windows.h>
#elif defined(__APPLE__)
#include <VideoToolbox/VideoToolbox.h>
#elif defined(__ANDROID__)
#include <SDL_system.h>
#include <jni.h>
#include <libavcodec/jni.h>
#include <libavutil/opt.h>
#endif
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>
#include <libswscale/swscale.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include "pyro/renderer.h"
#include "frame_timing.h"

enum { MAX_SURFACES = 32 };

#ifdef __APPLE__
// Benchmark only (bench-video). All zero for every other command, which keeps
// the shipped path with no clock reads. Times are {wall, thread CPU} ns.
// timers: 0 off, 1 both clocks, 2 wall only.
typedef struct {
  int stage, timers, source_format, output_format, source_stride[4];
  uint64_t alloc[2], copy[2], send[2], receive[2], download[2], export_[2];
  uint64_t hardware_frames, download_buffers;
  const uint8_t *download_data;
} M7Bench;
enum { BENCH_FULL, BENCH_NO_DOWNLOAD, BENCH_NO_EXPORT, BENCH_REUSE };
M7Bench ml_bench;
const char *ml_bench_format(int format) { return av_get_pix_fmt_name(format); }
static void bench_mark(uint64_t t[2]) {
  if (!ml_bench.timers) return;
  t[0] = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
  if (ml_bench.timers == 1) t[1] = clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID);
}
static void bench_lap(const uint64_t t[2], uint64_t sum[2]) {
  if (!ml_bench.timers) return;
  sum[0] += clock_gettime_nsec_np(CLOCK_UPTIME_RAW) - t[0];
  if (ml_bench.timers == 1) sum[1] += clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) - t[1];
}
#define BENCH_STAGE(x) (ml_bench.stage == (x))
#define BENCH_TIMED(field, statement)                \
  do {                                               \
    uint64_t bench_t[2] = {0, 0};                    \
    bench_mark(bench_t);                             \
    statement;                                       \
    bench_lap(bench_t, ml_bench.field);              \
  } while (0)
#else
#define BENCH_STAGE(x) 0
#define BENCH_TIMED(field, statement) statement
#endif

typedef struct {
#ifdef _WIN32
  HMODULE dll;
#endif
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  Provider *pyro;
  void (*destroy)(Provider *);
  const char *(*failure)(Provider *);
  int (*decode)(Provider *, const uint8_t *, size_t, const M7PyroPacket *,
                size_t, uint32_t, uint8_t *, size_t);
  int (*decode_planes)(Provider *, const uint8_t *, size_t, const M7PyroPacket *,
                       size_t, uint32_t, const M7PyroPlanes *);
  M7FrameMeta metadata;
  int pending;
#endif
  int width, height;
  enum AVPixelFormat hw, pixels;
  struct SwsContext *convert;
  AVCodecContext *codec;
  AVPacket *packet;
  AVFrame *frame;
  AVFrame *download;
#ifdef __ANDROID__
  // MediaCodec can produce an older picture after a later packet was sent.
  // Its byte-buffer API reports the input timestamp, not an opaque pointer.
  struct {
    int64_t pts;
    M7FrameMeta meta;
  } media_tags[MAX_SURFACES];
  int pending_count, draining;
  int64_t last_pts;
#endif
  uint64_t acquired;
  uint64_t released;
} Decoder;

const char *ml_decoder_last_failure(Decoder *decoder) {
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  if (decoder->pyro && decoder->failure) return decoder->failure(decoder->pyro);
#else
  (void)decoder;
#endif
  return NULL;
}

void ml_decoder_close(Decoder *decoder) {
  if (decoder) {
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
    if (decoder->pyro)
      decoder->destroy(decoder->pyro);
#endif
#ifdef _WIN32
    if (decoder->dll)
      FreeLibrary(decoder->dll);
#endif
    sws_freeContext(decoder->convert);
    av_frame_free(&decoder->download);
    av_frame_free(&decoder->frame);
    av_packet_free(&decoder->packet);
    avcodec_free_context(&decoder->codec);
    free(decoder);
  }
}

static int supported_pool_format(const Decoder *decoder, enum AVPixelFormat format) {
  if (decoder->hw != AV_PIX_FMT_VAAPI ||
      (decoder->pixels != AV_PIX_FMT_YUV444P && decoder->pixels != AV_PIX_FMT_YUV444P10LE))
    return format == AV_PIX_FMT_NV12 || format == AV_PIX_FMT_P010LE;

  // VA-API drivers expose 4:4:4 as planar or packed YUV. Do not accept
  // a lower precision surface, even when the driver opened successfully.
  const AVPixFmtDescriptor *desc = av_pix_fmt_desc_get(format);
  const int depth = decoder->pixels == AV_PIX_FMT_YUV444P10LE ? 10 : 8;
  return desc && desc->nb_components >= 3 &&
         !(desc->flags & (AV_PIX_FMT_FLAG_HWACCEL | AV_PIX_FMT_FLAG_RGB)) &&
         !desc->log2_chroma_w && !desc->log2_chroma_h &&
         desc->comp[0].depth == depth && desc->comp[1].depth == depth &&
         desc->comp[2].depth == depth &&
         (format == decoder->pixels || sws_isSupportedInput(format));
}

#ifdef __ANDROID__
static const AVCodec *mediacodec_decoder(int fmt) {
  // FFmpeg's MediaCodec byte-buffer path exports 8-bit 4:2:0. A Java
  // Surface would bypass the SDK's planar filters and presentation hooks.
  const char *name;
  switch (fmt) {
  case 1: name = "h264_mediacodec"; break;
  case 0x100: name = "hevc_mediacodec"; break;
  case 0x1000: name = "av1_mediacodec"; break;
  default: return NULL;
  }
  const AVCodec *codec = avcodec_find_decoder_by_name(name);
  if (!codec || !(codec->capabilities & AV_CODEC_CAP_HARDWARE))
    return NULL;
  // SDLActivity owns the process VM. Standalone native binaries can still
  // use the software decoders when a JVM or MediaCodec is unavailable.
  if (!av_jni_get_java_vm(NULL)) {
    JNIEnv *env = SDL_AndroidGetJNIEnv();
    JavaVM *vm = NULL;
    if (!env || (*env)->GetJavaVM(env, &vm) != JNI_OK || !vm ||
        av_jni_set_java_vm(vm, NULL) < 0)
      return NULL;
  }
  return codec;
}
#endif

#ifdef __APPLE__
static int videotoolbox_available(const AVCodec *codec, int fmt) {
  CMVideoCodecType type;
  // Only the negotiated 4:2:0 profiles have a matching NV12 or P010 path.
  switch (fmt) {
  case 1: type = kCMVideoCodecType_H264; break;
  case 0x100:
  case 0x200: type = kCMVideoCodecType_HEVC; break;
  case 0x1000:
  case 0x2000: type = kCMVideoCodecType_AV1; break;
  default: return 0;
  }
  if (!codec) return 0;
  // An FFmpeg build may have a VideoToolbox device but no accelerator for
  // this particular codec, or the Mac may only support software decoding.
  for (int i = 0;; ++i) {
    const AVCodecHWConfig *config = avcodec_get_hw_config(codec, i);
    if (!config) return 0;
    if (config->device_type == AV_HWDEVICE_TYPE_VIDEOTOOLBOX &&
        config->pix_fmt == AV_PIX_FMT_VIDEOTOOLBOX &&
        (config->methods & AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX)) {
      if (__builtin_available(macOS 10.13, *))
        return VTIsHardwareDecodeSupported(type);
      return 0;
    }
  }
}
#endif

static enum AVPixelFormat select_hardware(AVCodecContext *context,
                                          const enum AVPixelFormat *formats) {
  const Decoder *decoder = context->opaque;
  for (const enum AVPixelFormat *format = formats; *format != AV_PIX_FMT_NONE;
       ++format) {
    if (*format != decoder->hw) {
      continue;
    }
    // VideoToolbox manages its own CVPixelBuffer pool. FFmpeg attaches
    // the actual format and color range to each frame's hardware context.
    if (*format == AV_PIX_FMT_VIDEOTOOLBOX)
      return *format;
    AVBufferRef *pool = NULL;
    int status = avcodec_get_hw_frames_parameters(
        context, context->hw_device_ctx, *format, &pool);
    if (status < 0) {
      av_log(context, AV_LOG_WARNING,
             "Hardware frame pool parameters rejected (%d)\n", status);
      return AV_PIX_FMT_NONE;
    }
    AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    if (!supported_pool_format(decoder, frames->sw_format) ||
        frames->initial_pool_size < 0 ||
        frames->initial_pool_size > MAX_SURFACES ||
        frames->width > decoder->width + 127 ||
        frames->height > decoder->height + (decoder->hw == AV_PIX_FMT_D3D11 ? 127 : 32)) {
      av_log(context, AV_LOG_WARNING,
             "Unsupported hardware pool: format %d size %d extent %dx%d\n",
             frames->sw_format, frames->initial_pool_size, frames->width,
             frames->height);
      av_buffer_unref(&pool);
      return AV_PIX_FMT_NONE;
    }
    // FFmpeg can request a dynamically growing VA-API pool (size 0).
    // This fixed profile explicitly caps the pool instead.
    if (frames->initial_pool_size == 0) {
      frames->initial_pool_size = MAX_SURFACES;
    }
    status = av_hwframe_ctx_init(pool);
    if (status < 0) {
      av_log(context, AV_LOG_WARNING,
             "Initializing bounded hardware frame pool failed (%d)\n", status);
      av_buffer_unref(&pool);
      return AV_PIX_FMT_NONE;
    }
    av_buffer_unref(&context->hw_frames_ctx);
    context->hw_frames_ctx = pool;
    return *format;
  }
  return AV_PIX_FMT_NONE;
}

Decoder *ml_decoder_open(const char *vaapi_path, int system_hardware, int fmt,
                         unsigned width, unsigned height) {
  const AVCodec *codec =
      avcodec_find_decoder((fmt & 15)      ? AV_CODEC_ID_H264
                           : (fmt & 0xf00) ? AV_CODEC_ID_HEVC
                                           : AV_CODEC_ID_AV1);
  // The default AV1 decoder may be software-only (e.g. dav1d).
  if ((system_hardware || vaapi_path) && (fmt & 0xf000))
    codec = avcodec_find_decoder_by_name("av1");
#ifdef __APPLE__
  if (vaapi_path || (system_hardware && !videotoolbox_available(codec, fmt)))
    return NULL;
#elif defined(__ANDROID__)
  if (vaapi_path) return NULL;
  if (system_hardware) {
    codec = mediacodec_decoder(fmt);
    if (!codec) return NULL;
  } else if (codec && (codec->capabilities & AV_CODEC_CAP_HARDWARE)) {
    return NULL;
  }
#endif
  Decoder *decoder = calloc(1, sizeof(*decoder));
  if (!decoder) {
    return NULL;
  }
  decoder->width=width; decoder->height=height;
  if (fmt & 0xf0000) {
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
#ifdef M7_STATIC_PYRO
    decoder->failure = m7_pyro_last_failure;
    decoder->destroy = m7_pyro_close;
    decoder->decode = m7_pyro_decode_v2;
    decoder->decode_planes = m7_pyro_decode_planes;
    decoder->pyro = m7_pyro_open_v2(fmt, width, height);
#else
    decoder->dll = LoadLibraryExW(L"moonlight7-pyro.dll", NULL,
                                  LOAD_LIBRARY_SEARCH_APPLICATION_DIR |
                                      LOAD_LIBRARY_SEARCH_SYSTEM32);
    if (decoder->dll) {
      Provider *(*open)(int,int,int) = (Provider *(*)(int,int,int))(uintptr_t)GetProcAddress(
          decoder->dll, "m7_pyro_open_v2");
      decoder->failure = (const char *(*)(Provider *))(uintptr_t)GetProcAddress(decoder->dll, "m7_pyro_last_failure");
      decoder->destroy = (void (*)(Provider *))(uintptr_t)GetProcAddress(
          decoder->dll, "m7_pyro_close");
      decoder->decode =
          (int (*)(Provider *, const uint8_t *, size_t, const M7PyroPacket *,
                    size_t, uint32_t, uint8_t *, size_t))(
              uintptr_t)GetProcAddress(decoder->dll, "m7_pyro_decode_v2");
      decoder->decode_planes =
          (int (*)(Provider *, const uint8_t *, size_t, const M7PyroPacket *,
                    size_t, uint32_t, const M7PyroPlanes *))(
              uintptr_t)GetProcAddress(decoder->dll, "m7_pyro_decode_planes");
      if (open && decoder->destroy && decoder->decode)
        decoder->pyro = open(fmt,width,height);
    }
#endif
    if (!decoder->pyro || !(decoder->packet = av_packet_alloc())) {
      ml_decoder_close(decoder);
      return NULL;
    }
    return decoder;
#else
    free(decoder);
    return NULL;
#endif
  }
  if (!codec || !(decoder->codec = avcodec_alloc_context3(codec)) ||
      !(decoder->packet = av_packet_alloc()) ||
      !(decoder->frame = av_frame_alloc())) {
    ml_decoder_close(decoder);
    return NULL;
  }
  decoder->pixels =
      (fmt & 0xaa00)
          ? ((fmt & 0xcc04) ? AV_PIX_FMT_YUV444P10LE : AV_PIX_FMT_YUV420P10LE)
          : ((fmt & 0xcc04) ? AV_PIX_FMT_YUV444P : AV_PIX_FMT_YUV420P);
  enum AVHWDeviceType device = AV_HWDEVICE_TYPE_NONE;
  decoder->hw = AV_PIX_FMT_NONE;
  if (vaapi_path) {
    device = AV_HWDEVICE_TYPE_VAAPI;
    decoder->hw = AV_PIX_FMT_VAAPI;
  } else if (system_hardware) {
#ifdef __APPLE__
    device = AV_HWDEVICE_TYPE_VIDEOTOOLBOX;
    decoder->hw = AV_PIX_FMT_VIDEOTOOLBOX;
#elif defined(__ANDROID__)
    // The Java wrapper selects by MediaCodecList and filters software
    // codecs. The NDK wrapper can silently fall back to any decoder by MIME.
    if (!decoder->codec->priv_data ||
        av_opt_set_int(decoder->codec->priv_data, "ndk_codec", 0, 0) < 0) {
      ml_decoder_close(decoder);
      return NULL;
    }
    decoder->hw = AV_PIX_FMT_MEDIACODEC;
    decoder->codec->width = width;
    decoder->codec->height = height;
    decoder->codec->pkt_timebase = AV_TIME_BASE_Q;
#else
    device = AV_HWDEVICE_TYPE_D3D11VA;
    decoder->hw = AV_PIX_FMT_D3D11;
#endif
  }
  decoder->codec->opaque = decoder;
  decoder->codec->max_pixels = ((width+31)&~31u)*((height+31)&~31u);
  decoder->codec->thread_count = 1;
  decoder->codec->flags |= AV_CODEC_FLAG_LOW_DELAY | AV_CODEC_FLAG_COPY_OPAQUE;
  if (device != AV_HWDEVICE_TYPE_NONE) {
    decoder->download = av_frame_alloc();
    if (!decoder->download ||
        av_hwdevice_ctx_create(&decoder->codec->hw_device_ctx, device,
                               vaapi_path, NULL, 0) < 0) {
      ml_decoder_close(decoder);
      return NULL;
    }
    decoder->codec->get_format = select_hardware;
  }
  if (avcodec_open2(decoder->codec, codec, NULL) < 0) {
    ml_decoder_close(decoder);
    return NULL;
  }
  return decoder;
}

void ml_decoder_reset(Decoder *decoder) {
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  if (decoder->pyro) {
    decoder->pending = 0;
    av_packet_unref(decoder->packet);
    return;
  }
#endif
#ifdef __ANDROID__
  decoder->pending_count = decoder->draining = 0;
#endif
  avcodec_flush_buffers(decoder->codec);
}

#ifdef __ANDROID__
int ml_decoder_drain(void *handle) {
  Decoder *decoder = handle;
  if (decoder->hw != AV_PIX_FMT_MEDIACODEC) return AVERROR(EINVAL);
  decoder->draining = 1;
  return avcodec_send_packet(decoder->codec, NULL);
}
#endif

int ml_decoder_send(Decoder *decoder, const uint8_t *data, int len,
                    const M7FrameMeta *input) {
  int result;
  BENCH_TIMED(alloc, result = av_new_packet(decoder->packet, len));
  if (result < 0) {
    return result;
  }
  BENCH_TIMED(copy, memcpy(decoder->packet->data, data, (size_t)len));
  M7FrameMeta metadata = *input;
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  if (decoder->pyro) {
    decoder->metadata = metadata;
    decoder->pending = 1;
    return 0;
  }
#endif
#ifdef __ANDROID__
  if (decoder->hw == AV_PIX_FMT_MEDIACODEC) {
    if (decoder->pending_count >= MAX_SURFACES) {
      av_packet_unref(decoder->packet);
      return AVERROR(ENOBUFS);
    }
    metadata.decode_submit_us = ml_frame_clock();
    int64_t pts = (int64_t)metadata.decode_submit_us;
    if (pts <= decoder->last_pts) pts = decoder->last_pts + 1;
    decoder->packet->pts = decoder->packet->dts = pts;
    result = avcodec_send_packet(decoder->codec, decoder->packet);
    av_packet_unref(decoder->packet);
    if (result >= 0) {
      int slot = decoder->pending_count++;
      decoder->last_pts = pts;
      decoder->media_tags[slot].pts = pts;
      decoder->media_tags[slot].meta = metadata;
    }
    return result;
  }
#endif
  decoder->packet->opaque_ref = av_buffer_alloc(sizeof metadata);
  if (!decoder->packet->opaque_ref) {
    av_packet_unref(decoder->packet);
    return AVERROR(ENOMEM);
  }
  metadata.decode_submit_us = ml_frame_clock();
  memcpy(decoder->packet->opaque_ref->data, &metadata, sizeof metadata);
  BENCH_TIMED(send, result = avcodec_send_packet(decoder->codec, decoder->packet));
  av_packet_unref(decoder->packet);
  return result;
}

static int export_frame(Decoder *d, AVFrame *f, uint8_t *out, int len) {
  const AVPixFmtDescriptor *desc = av_pix_fmt_desc_get(f->format),
                           *want = av_pix_fmt_desc_get(d->pixels);
  if (!desc || !want || desc->comp[0].depth != want->comp[0].depth ||
      desc->log2_chroma_w != want->log2_chroma_w ||
      desc->log2_chroma_h != want->log2_chroma_h ||
      av_image_get_buffer_size(d->pixels, d->width, d->height, 1) != len)
    return AVERROR_INVALIDDATA;
  if (f->format == d->pixels)
    return av_image_copy_to_buffer(out, len, (const uint8_t *const *)f->data,
                                   f->linesize, f->format, d->width, d->height, 1);
  d->convert =
      sws_getCachedContext(d->convert, d->width, d->height, f->format, d->width, d->height,
                           d->pixels, SWS_POINT, NULL, NULL, NULL);
  uint8_t *planes[4];
  int stride[4];
  if (!d->convert || av_image_fill_arrays(planes, stride, out, d->pixels, d->width,
                                          d->height, 1) != len)
    return AVERROR_INVALIDDATA;
  return sws_scale(d->convert, (const uint8_t *const *)f->data, f->linesize, 0,
                   d->height, planes, stride) == d->height
             ? len
             : AVERROR_INVALIDDATA;
}
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
int ml_decoder_can_write_planes(void *handle, int hdr) {
    Decoder *decoder = handle;
    // The direct planar shaders accept studio range only.
    return decoder->pyro && decoder->pending && decoder->decode_planes &&
           !(decoder->metadata.tags[2] & 2) && (int)decoder->metadata.tags[3] == hdr;
}

int ml_decoder_receive_pyro(void *handle, uint8_t *out, int out_len,
                            M7FrameMeta *meta, const M7PyroPacket *packets,
                            size_t packet_count, uint32_t critical_packets,
                            const M7PyroPlanes *planes) {
    Decoder *decoder = handle;
    if (!decoder->pending)
      return 0;
    decoder->pending = 0;
    decoder->metadata.decode_submit_us = ml_frame_clock();
    int r = planes
        ? decoder->decode_planes(decoder->pyro, decoder->packet->data,
                                 decoder->packet->size, packets, packet_count,
                                 critical_packets, planes)
        : decoder->decode(decoder->pyro, decoder->packet->data,
                          decoder->packet->size, packets, packet_count,
                          critical_packets, out, out_len);
    *meta = decoder->metadata;
    av_packet_unref(decoder->packet);
    if (r > 0) {
      decoder->acquired++;
      decoder->released++;
    }
    return r;
}
#endif

static int frame_metadata(Decoder *decoder, M7FrameMeta *meta) {
  const AVFrame *frame = decoder->frame;
#ifdef __ANDROID__
  if (decoder->hw == AV_PIX_FMT_MEDIACODEC) {
    for (int i = 0; i < decoder->pending_count; ++i) {
      if (decoder->media_tags[i].pts == frame->pts) {
        *meta = decoder->media_tags[i].meta;
        decoder->media_tags[i] = decoder->media_tags[--decoder->pending_count];
        return 0;
      }
    }
    return AVERROR_INVALIDDATA;
  }
#endif
  if (!frame->opaque_ref || frame->opaque_ref->size != sizeof(*meta))
    return AVERROR_INVALIDDATA;
  memcpy(meta, frame->opaque_ref->data, sizeof(*meta));
  return 0;
}

// Mirrors runtime/native/metal_direct.h. A callback keeps the renderer's
// symbols out of the separately linked decoder.
typedef int32_t (*MlSurfaceImport)(void *ctx, void *pixel_buffer, int32_t full_range);
typedef struct {
  MlSurfaceImport import;
  void *ctx;
  int *direct, *reason;
} SurfaceOffer;

#ifdef __APPLE__
enum { SURFACE_METADATA = -16 }; // ML_METAL_METADATA
// The direct shader is BT.709 SDR and shows the whole progressive picture.
static int offer_surface(Decoder *decoder, const M7FrameMeta *meta, const SurfaceOffer *offer) {
  const AVFrame *frame = decoder->frame;
  if ((frame->colorspace != AVCOL_SPC_BT709 && frame->colorspace != AVCOL_SPC_UNSPECIFIED) ||
      frame->color_trc == AVCOL_TRC_SMPTE2084 || frame->color_trc == AVCOL_TRC_ARIB_STD_B67 ||
      frame->color_primaries == AVCOL_PRI_BT2020 || meta->tags[3] ||
      frame->crop_top || frame->crop_bottom || frame->crop_left || frame->crop_right ||
      (frame->flags & AV_FRAME_FLAG_INTERLACED))
    return SURFACE_METADATA;
  static _Atomic int assumed;
  if (frame->colorspace == AVCOL_SPC_UNSPECIFIED && !assumed++) {
    av_log(decoder->codec, AV_LOG_INFO, "Unspecified colour matrix, assuming BT.709\n");
  }
  // Negative lets the importer go by the surface's own pixel format.
  const int full = frame->color_range == AVCOL_RANGE_JPEG ? 1
                 : frame->color_range == AVCOL_RANGE_MPEG ? 0 : -1;
  return offer->import(offer->ctx, frame->data[3], full);
}
#endif

static int receive_common(Decoder *decoder, uint8_t *out, int out_len,
                          M7FrameMeta *meta, const SurfaceOffer *offer) {
  int result;
  BENCH_TIMED(receive, result = avcodec_receive_frame(decoder->codec, decoder->frame));
#ifdef __ANDROID__
  if (decoder->draining) {
    // Output format and buffer changes can precede the final pictures.
    // MediaCodec itself bounds the wait for each end-of-stream dequeue.
    for (int i = 0; i < 4 && result == AVERROR(EAGAIN); ++i)
      result = avcodec_receive_frame(decoder->codec, decoder->frame);
    if (result == AVERROR(EAGAIN)) return AVERROR(ETIMEDOUT);
    if (result == AVERROR_EOF && decoder->pending_count)
      return AVERROR_INVALIDDATA;
  }
#endif
  if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
    return 0;
  }
  if (result < 0) {
    return result;
  }
  AVFrame *frame = decoder->frame;
  if (frame_metadata(decoder, meta) < 0) {
    av_frame_unref(frame);
    return AVERROR_INVALIDDATA;
  }
  const int hardware = decoder->hw != AV_PIX_FMT_NONE;
  if (hardware) {
    ++decoder->acquired;
  }
  // MediaCodec exports a copied CPU buffer. The other accelerators must
  // deliver their requested native surface for explicit download.
  const int surface = frame->format == decoder->hw;
  int taken = 0;
  if (frame->width != decoder->width || frame->height != decoder->height ||
      surface != (decoder->download != NULL)) {
    result = AVERROR_INVALIDDATA;
  } else if (decoder->download) {
#ifdef __APPLE__
    ml_bench.hardware_frames += frame->format == AV_PIX_FMT_VIDEOTOOLBOX;
    if (offer) {
      *offer->reason = offer_surface(decoder, meta, offer);
      *offer->direct = taken = *offer->reason == 0;
    }
#else
    (void)offer;
#endif
    // A skipped stage still reports a picture: 0 would mean "no frame".
    if (taken || BENCH_STAGE(BENCH_NO_DOWNLOAD)) {
      result = out_len;
    } else {
      BENCH_TIMED(download, result = av_hwframe_transfer_data(decoder->download, frame, 0));
#ifdef __APPLE__
      if (result >= 0) {
        AVFrame *d = decoder->download;
        ml_bench.download_buffers += d->data[0] != ml_bench.download_data;
        ml_bench.download_data = d->data[0];
        ml_bench.source_format = d->format;
        ml_bench.output_format = decoder->pixels;
        memcpy(ml_bench.source_stride, d->linesize, sizeof ml_bench.source_stride);
      }
#endif
      if (result >= 0) {
        if (BENCH_STAGE(BENCH_NO_EXPORT) || BENCH_STAGE(BENCH_REUSE))
          result = out_len;
        else
          BENCH_TIMED(export_, result = export_frame(decoder, decoder->download, out, out_len));
      }
      if (!BENCH_STAGE(BENCH_REUSE))
        av_frame_unref(decoder->download);
    }
  } else {
    result = export_frame(decoder, frame, out, out_len);
  }
  av_frame_unref(frame);
  if (hardware) {
    ++decoder->released;
  }
  return result;
}

int ml_decoder_receive(Decoder *decoder, uint8_t *out, int out_len,
                       M7FrameMeta *meta, const M7PyroPacket *packets,
                       size_t packet_count, uint32_t critical_packets) {
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  if (decoder->pyro)
    return ml_decoder_receive_pyro(decoder, out, out_len, meta, packets,
                                   packet_count, critical_packets, NULL);
#else
  (void)packets;
  (void)packet_count;
  (void)critical_packets;
#endif
  return receive_common(decoder, out, out_len, meta, NULL);
}

#ifdef __APPLE__
int ml_decoder_receive_direct(void *handle, uint8_t *out, int out_len, void *meta,
                              MlSurfaceImport import, void *ctx, int *direct, int *reason) {
  const SurfaceOffer offer = {import, ctx, direct, reason};
  *direct = *reason = 0;
  return receive_common(handle, out, out_len, meta, import ? &offer : NULL);
}
#endif

void ml_decoder_surface_counts(const Decoder *decoder, uint64_t *acquired,
                               uint64_t *released) {
  *acquired = decoder->acquired;
  *released = decoder->released;
}

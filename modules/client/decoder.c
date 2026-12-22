// FFmpeg owns codec layouts and VA-API surfaces. Only canonical planar pixels
// and scoped output-frame lease counts cross the ABI.
#ifdef _WIN32
#include <windows.h>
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

static enum AVPixelFormat select_vaapi(AVCodecContext *context,
                                       const enum AVPixelFormat *formats) {
  for (const enum AVPixelFormat *format = formats; *format != AV_PIX_FMT_NONE;
       ++format) {
    if (*format != ((Decoder *)context->opaque)->hw) {
      continue;
    }
    AVBufferRef *pool = NULL;
    int status = avcodec_get_hw_frames_parameters(
        context, context->hw_device_ctx, *format, &pool);
    if (status < 0) {
      av_log(context, AV_LOG_WARNING,
             "VA-API frame pool parameters rejected (%d)\n", status);
      return AV_PIX_FMT_NONE;
    }
    AVHWFramesContext *frames = (AVHWFramesContext *)pool->data;
    if ((frames->sw_format != AV_PIX_FMT_NV12 &&
         frames->sw_format != AV_PIX_FMT_P010LE) ||
        frames->initial_pool_size < 0 ||
        frames->initial_pool_size > MAX_SURFACES ||
        frames->width > ((Decoder *)context->opaque)->width + 127 ||
        frames->height >
            ((Decoder *)context->opaque)->height + (context->opaque && ((Decoder *)context->opaque)->hw ==
                                             AV_PIX_FMT_D3D11
                          ? 127
                          : 32)) {
      av_log(context, AV_LOG_WARNING,
             "Unsupported VA-API pool: format %d size %d extent %dx%d\n",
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
             "Initializing bounded VA-API frame pool failed (%d)\n", status);
      av_buffer_unref(&pool);
      return AV_PIX_FMT_NONE;
    }
    av_buffer_unref(&context->hw_frames_ctx);
    context->hw_frames_ctx = pool;
    return *format;
  }
  return AV_PIX_FMT_NONE;
}

Decoder *ml_decoder_open(const char *vaapi_path, int d3d, int fmt,unsigned width,unsigned height) {
  const AVCodec *codec =
      avcodec_find_decoder((fmt & 15)      ? AV_CODEC_ID_H264
                           : (fmt & 0xf00) ? AV_CODEC_ID_HEVC
                                           : AV_CODEC_ID_AV1);
  if (d3d && (fmt & 0xf000))
    codec = avcodec_find_decoder_by_name("av1");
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
  decoder->hw = d3d ? AV_PIX_FMT_D3D11 : AV_PIX_FMT_VAAPI;
  decoder->codec->opaque = decoder;
  decoder->codec->max_pixels = ((width+31)&~31u)*((height+31)&~31u);
  decoder->codec->thread_count = 1;
  decoder->codec->flags |= AV_CODEC_FLAG_LOW_DELAY | AV_CODEC_FLAG_COPY_OPAQUE;
  if (vaapi_path || d3d) {
    decoder->download = av_frame_alloc();
    if (!decoder->download ||
        av_hwdevice_ctx_create(&decoder->codec->hw_device_ctx,
                               d3d ? AV_HWDEVICE_TYPE_D3D11VA
                                   : AV_HWDEVICE_TYPE_VAAPI,
                               vaapi_path, NULL, 0) < 0) {
      ml_decoder_close(decoder);
      return NULL;
    }
    decoder->codec->get_format = select_vaapi;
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
  avcodec_flush_buffers(decoder->codec);
}

int ml_decoder_send(Decoder *decoder, const uint8_t *data, int len,
                    const M7FrameMeta *input) {
  int result = av_new_packet(decoder->packet, len);
  if (result < 0) {
    return result;
  }
  memcpy(decoder->packet->data, data, (size_t)len);
  M7FrameMeta metadata = *input;
#if defined(_WIN32) || defined(M7_STATIC_PYRO)
  if (decoder->pyro) {
    decoder->metadata = metadata;
    decoder->pending = 1;
    return 0;
  }
#endif
  decoder->packet->opaque_ref = av_buffer_alloc(sizeof metadata);
  if (!decoder->packet->opaque_ref) {
    av_packet_unref(decoder->packet);
    return AVERROR(ENOMEM);
  }
  metadata.decode_submit_us = ml_frame_clock();
  memcpy(decoder->packet->opaque_ref->data, &metadata, sizeof metadata);
  result = avcodec_send_packet(decoder->codec, decoder->packet);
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
  int result = avcodec_receive_frame(decoder->codec, decoder->frame);
  if (result == AVERROR(EAGAIN) || result == AVERROR_EOF) {
    return 0;
  }
  if (result < 0) {
    return result;
  }
  AVFrame *frame = decoder->frame;
  if (!frame->opaque_ref || frame->opaque_ref->size != sizeof(*meta)) {
    av_frame_unref(frame);
    return AVERROR_INVALIDDATA;
  }
  memcpy(meta, frame->opaque_ref->data, sizeof(*meta));
  const int hardware = frame->format == decoder->hw;
  if (hardware) {
    ++decoder->acquired;
  }
  if (frame->width != decoder->width || frame->height != decoder->height ||
      hardware != (decoder->download != NULL)) {
    result = AVERROR_INVALIDDATA;
  } else if (hardware) {
    result = av_hwframe_transfer_data(decoder->download, frame, 0);
    if (result >= 0) {
      result = export_frame(decoder, decoder->download, out, out_len);
    }
    av_frame_unref(decoder->download);
  } else {
    result = export_frame(decoder, frame, out, out_len);
  }
  av_frame_unref(frame);
  if (hardware) {
    ++decoder->released;
  }
  return result;
}

void ml_decoder_surface_counts(const Decoder *decoder, uint64_t *acquired,
                               uint64_t *released) {
  *acquired = decoder->acquired;
  *released = decoder->released;
}

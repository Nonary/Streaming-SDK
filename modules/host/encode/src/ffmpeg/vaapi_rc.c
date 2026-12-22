#include <errno.h>
#include <string.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/mem.h>
#include "vaapi_rc.h"

/* Some supported distribution builds use the previous public FFmpeg names. */
#ifndef AV_PROFILE_H264_HIGH
#define AV_PROFILE_H264_HIGH FF_PROFILE_H264_HIGH
#define AV_PROFILE_HEVC_MAIN FF_PROFILE_HEVC_MAIN
#define AV_PROFILE_HEVC_MAIN_10 FF_PROFILE_HEVC_MAIN_10
#define AV_PROFILE_AV1_MAIN FF_PROFILE_AV1_MAIN
#endif

static VAProfile vaapi_profile(AVCodecContext *codec, enum AVPixelFormat format) {
  switch (codec->codec_id) {
    case AV_CODEC_ID_H264:
      if (format != AV_PIX_FMT_NV12) return VAProfileNone;
      codec->profile = AV_PROFILE_H264_HIGH;
      return VAProfileH264High;
    case AV_CODEC_ID_HEVC:
      if (format == AV_PIX_FMT_NV12) {
        codec->profile = AV_PROFILE_HEVC_MAIN;
        return VAProfileHEVCMain;
      }
      codec->profile = AV_PROFILE_HEVC_MAIN_10;
      return VAProfileHEVCMain10;
    case AV_CODEC_ID_AV1:
      codec->profile = AV_PROFILE_AV1_MAIN;
      return VAProfileAV1Profile0;
    default:
      return VAProfileNone;
  }
}

static struct vibe_vaapi_entrypoint entrypoint_caps(VADisplay display, VAProfile profile,
                                                  VAEntrypoint entry, unsigned int format) {
  VAConfigAttrib attributes[] = {
    {VAConfigAttribRTFormat, VA_ATTRIB_NOT_SUPPORTED},
    {VAConfigAttribRateControl, VA_ATTRIB_NOT_SUPPORTED},
    {VAConfigAttribEncMaxSlices, VA_ATTRIB_NOT_SUPPORTED},
  };
  if (vaGetConfigAttributes(display, profile, entry, attributes, 3) != VA_STATUS_SUCCESS)
    return (struct vibe_vaapi_entrypoint){VIBE_VAAPI_CQP, 1};
  if (attributes[0].value != VA_ATTRIB_NOT_SUPPORTED && !(attributes[0].value & format))
    return (struct vibe_vaapi_entrypoint){0};
  uint32_t rc = attributes[1].value;
  uint32_t modes = 0;
  if (rc == VA_ATTRIB_NOT_SUPPORTED || (rc & VA_RC_CQP)) modes |= VIBE_VAAPI_CQP;
  if (rc != VA_ATTRIB_NOT_SUPPORTED && (rc & VA_RC_CBR)) modes |= VIBE_VAAPI_CBR;
  if (rc != VA_ATTRIB_NOT_SUPPORTED && (rc & VA_RC_VBR)) modes |= VIBE_VAAPI_VBR;
  uint32_t slices = attributes[2].value;
  if (!slices || slices == VA_ATTRIB_NOT_SUPPORTED) slices = 1;
  return (struct vibe_vaapi_entrypoint){modes, slices};
}

static int read_caps(VADisplay display, VAProfile profile, unsigned int format,
                     struct vibe_vaapi_caps *caps) {
  const char *vendor = vaQueryVendorString(display);
  caps->intel = vendor && strstr(vendor, "Intel");
  int limit = vaMaxNumEntrypoints(display);
  if (limit <= 0) return 0;
  VAEntrypoint *entries = av_malloc_array(limit, sizeof(*entries));
  if (!entries) return AVERROR(ENOMEM);
  int count = 0;
  VAStatus status = vaQueryConfigEntrypoints(display, profile, entries, &count);
  if (status == VA_STATUS_SUCCESS && count >= 0 && count <= limit) {
    caps->verified = 1;
    VAEntrypoint normal = 0;
    for (int i = 0; i < count; ++i) {
      if (entries[i] == VAEntrypointEncSliceLP)
        caps->low_power = entrypoint_caps(display, profile, entries[i], format);
      if (entries[i] == VAEntrypointEncSlice ||
          (!normal && entries[i] == VAEntrypointEncPicture))
        normal = entries[i];
    }
    if (normal) caps->normal = entrypoint_caps(display, profile, normal, format);
  } else if (status == VA_STATUS_ERROR_UNSUPPORTED_PROFILE) {
    caps->verified = 1;
  }
  av_free(entries);
  return 0;
}

int vibe_vaapi_configure(AVCodecContext *codec, enum AVPixelFormat format,
                         AVDictionary **options, const struct vibe_vaapi_policy *policy) {
  if (!codec->hw_device_ctx) return AVERROR(EINVAL);
  const AVHWDeviceContext *device = (const AVHWDeviceContext *)codec->hw_device_ctx->data;
  if (device->type != AV_HWDEVICE_TYPE_VAAPI) return AVERROR(EINVAL);
  if (format != AV_PIX_FMT_NV12 && format != AV_PIX_FMT_P010) return AVERROR(EINVAL);
  VAProfile profile = vaapi_profile(codec, format);
  if (profile == VAProfileNone) return AVERROR(ENOTSUP);
  const AVVAAPIDeviceContext *vaapi = device->hwctx;
  struct vibe_vaapi_caps caps = {0};
  unsigned int rt_format = format == AV_PIX_FMT_NV12 ? VA_RT_FORMAT_YUV420 : VA_RT_FORMAT_YUV420_10;
  int status = read_caps(vaapi->display, profile, rt_format, &caps);
  if (status < 0) return status;
  struct vibe_vaapi_plan plan = {0};
  if (policy->select(policy->opaque, &caps, &plan)) return AVERROR(ENOTSUP);
  if (plan.rate_control == VIBE_VAAPI_AUTO) return 0;

  const char *mode;
  switch (plan.rate_control) {
    case VIBE_VAAPI_CQP:
      mode = "CQP";
      codec->global_quality = plan.qp;
      codec->bit_rate = codec->rc_max_rate = 0;
      break;
    case VIBE_VAAPI_CBR: mode = "CBR"; break;
    case VIBE_VAAPI_VBR: mode = "VBR"; break;
    default: return AVERROR(EINVAL);
  }
  codec->rc_min_rate = plan.rate_control == VIBE_VAAPI_CBR ? codec->bit_rate : 0;
  codec->rc_buffer_size = plan.buffer_size;
  codec->slices = codec->thread_count = plan.slices;
  status = av_dict_set_int(options, "low_power", plan.low_power, 0);
  if (status < 0) return status;
  status = av_dict_set(options, "rc_mode", mode, 0);
  return status < 0 ? status : 1;
}

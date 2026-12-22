/* The public FFmpeg AMF hardware context holds the version used by the P010
 * codec-open guard. Keep the real driver version everywhere except this
 * private device's synchronous open for the verified hardware tuple. */
#define COBJMACROS
#include <string.h>
#include <windows.h>
#include <d3d11.h>
#include <dxgi.h>
#include <libavcodec/avcodec.h>
#include <libavutil/version.h>

/* These FFmpeg majors use the supplied AMF device during the synchronous
 * P010 check. Revisit the temporary version change when auditing a new ABI. */
#if LIBAVUTIL_VERSION_MAJOR != 60 && LIBAVUTIL_VERSION_MAJOR != 61
#error Unverified FFmpeg AMF device ABI
#endif

#include <libavutil/hwcontext_amf.h>
#include <libavutil/hwcontext_d3d11va.h>
#include "abi.h"
#include "amf_main10_policy.h"

static int supported_adapter(ID3D11Device *device) {
  static const GUID dxgi_device_iid = {
      0x54ec77fa, 0x1377, 0x44e6, {0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c},
  };
  IDXGIDevice *dxgi = NULL;
  IDXGIAdapter *adapter = NULL;
  DXGI_ADAPTER_DESC desc = {0};
  int supported =
      device && SUCCEEDED(ID3D11Device_QueryInterface(device, &dxgi_device_iid, (void **)&dxgi)) && dxgi &&
      SUCCEEDED(IDXGIDevice_GetAdapter(dxgi, &adapter)) && adapter &&
      SUCCEEDED(IDXGIAdapter_GetDesc(adapter, &desc)) &&
      vibe_amf_main10_adapter(desc.VendorId, desc.DeviceId);
  if (adapter) IDXGIAdapter_Release(adapter);
  if (dxgi) IDXGIDevice_Release(dxgi);
  return supported;
}

struct codec_open {
  AVCodecContext *codec;
  const AVCodec *implementation;
  AVDictionary **options;
};

static int codec_open(void *opaque) {
  const struct codec_open *call = opaque;
  return avcodec_open2(call->codec, call->implementation, call->options);
}

int vibe_amf_main10_open(AVCodecContext *codec, const AVCodec *implementation,
                        AVDictionary **options, int *compatibility) {
  struct codec_open call = {codec, implementation, options};
  if (implementation->id != AV_CODEC_ID_HEVC || strcmp(implementation->name, "hevc_amf") ||
      codec->color_trc != AVCOL_TRC_SMPTE2084 || codec->pix_fmt != AV_PIX_FMT_D3D11 ||
      !codec->hw_device_ctx || !codec->hw_frames_ctx) {
    return codec_open(&call);
  }

  AVBufferRef *d3d_ref = codec->hw_device_ctx;
  const AVHWDeviceContext *d3d_hw = (const AVHWDeviceContext *)d3d_ref->data;
  const AVHWFramesContext *frames = (const AVHWFramesContext *)codec->hw_frames_ctx->data;
  if (!frames || frames->format != AV_PIX_FMT_D3D11 || frames->sw_format != AV_PIX_FMT_P010LE ||
      !d3d_hw || d3d_hw->type != AV_HWDEVICE_TYPE_D3D11VA || frames->device_ctx != d3d_hw ||
      !d3d_hw->hwctx || !supported_adapter(((const AVD3D11VADeviceContext *)d3d_hw->hwctx)->device)) {
    return codec_open(&call);
  }

  AVBufferRef *amf_ref = NULL;
  int derived = av_hwdevice_ctx_create_derived(&amf_ref, AV_HWDEVICE_TYPE_AMF, d3d_ref, 0);
  AVHWDeviceContext *amf_hw = amf_ref ? (AVHWDeviceContext *)amf_ref->data : NULL;
  AVAMFDeviceContext *amf = amf_hw && amf_hw->type == AV_HWDEVICE_TYPE_AMF ? amf_hw->hwctx : NULL;
  if (derived < 0 || !amf) {
    *compatibility = VIBE_AMF_MAIN10_CONTEXT_UNAVAILABLE;
  } else if (vibe_amf_main10_needed(amf->version)) {
    AVBufferRef *codec_amf = av_buffer_ref(amf_ref);
    if (codec_amf) {
      /* Retain an independent ref across both success and FFmpeg's open-error
       * cleanup so we can always restore the real version before releasing. */
      codec->hw_device_ctx = codec_amf;
      *compatibility = VIBE_AMF_MAIN10_OVERRIDE;
      int status = vibe_amf_main10_with_version(&amf->version, codec_open, &call);
      av_buffer_unref(&amf_ref);
      av_buffer_unref(&d3d_ref);
      return status;
    }
    *compatibility = VIBE_AMF_MAIN10_CONTEXT_UNAVAILABLE;
  }

  av_buffer_unref(&amf_ref);
  return codec_open(&call);
}

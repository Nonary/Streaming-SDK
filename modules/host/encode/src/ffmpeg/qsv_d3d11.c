/*
 * Copy a completed converter texture into the surface Quick Sync issued for
 * this submission. The reverse hardware mapping exposes a D3D11 texture and
 * array subresource. The encoder still receives its original QSV AVFrame.
 */
#define COBJMACROS
#include <errno.h>
#include <stdint.h>
#include <windows.h>
#include <d3d11.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include "abi.h"

static int same_device(ID3D11Device *a, ID3D11Device *b) {
  if (!a || !b) return 0;
  if (a == b) return 1;
  /* Compare canonical COM identities even when drivers wrap device interfaces. */
  static const GUID unknown_iid = {
      0, 0, 0, {0xc0, 0, 0, 0, 0, 0, 0, 0x46},
  };
  IUnknown *a_identity = NULL;
  IUnknown *b_identity = NULL;
  HRESULT a_status = ID3D11Device_QueryInterface(a, &unknown_iid, (void **)&a_identity);
  HRESULT b_status = ID3D11Device_QueryInterface(b, &unknown_iid, (void **)&b_identity);
  int equal = SUCCEEDED(a_status) && SUCCEEDED(b_status) && a_identity && a_identity == b_identity;
  if (b_identity) IUnknown_Release(b_identity);
  if (a_identity) IUnknown_Release(a_identity);
  return equal;
}

static int textures_match(const AVD3D11VADeviceContext *device,
                          ID3D11Texture2D *source, ID3D11Texture2D *target,
                          UINT subresource, UINT width, UINT height, DXGI_FORMAT format) {
  D3D11_TEXTURE2D_DESC source_desc, target_desc;
  ID3D11Texture2D_GetDesc(source, &source_desc);
  ID3D11Texture2D_GetDesc(target, &target_desc);
  if (source_desc.Width != width || source_desc.Height != height ||
      source_desc.Format != format || source_desc.MipLevels != 1 ||
      source_desc.ArraySize != 1 || source_desc.SampleDesc.Count != 1 ||
      target_desc.Width < width || target_desc.Height < height ||
      target_desc.Format != format || target_desc.MipLevels != 1 ||
      subresource >= target_desc.ArraySize || target_desc.SampleDesc.Count != 1 ||
      source_desc.SampleDesc.Quality != target_desc.SampleDesc.Quality ||
      (source == target && subresource == 0)) {
    return 0;
  }

  ID3D11Device *source_device = NULL;
  ID3D11Device *target_device = NULL;
  ID3D11Texture2D_GetDevice(source, &source_device);
  ID3D11Texture2D_GetDevice(target, &target_device);
  int equal = same_device(device->device, source_device) && same_device(device->device, target_device);
  if (target_device) ID3D11Device_Release(target_device);
  if (source_device) ID3D11Device_Release(source_device);
  return equal;
}

static int finish_copy(const AVD3D11VADeviceContext *device, ID3D11Query *completion) {
  for (;;) {
    BOOL complete = FALSE;
    device->lock(device->lock_ctx);
    HRESULT status = ID3D11DeviceContext_GetData(
        device->device_context, (ID3D11Asynchronous *)completion,
        &complete, sizeof(complete), D3D11_ASYNC_GETDATA_DONOTFLUSH);
    device->unlock(device->lock_ctx);
    if (status == S_OK && complete) return 0;

    /* A removed device has ceased accessing these resources. Other query
     * failures provide no such evidence. Keep the map and source alive while
     * the host supervises the retiring provider's bounded wait. */
    if (FAILED(ID3D11Device_GetDeviceRemovedReason(device->device))) {
      return AVERROR_EXTERNAL;
    }
    Sleep(1);
  }
}

int vibe_qsv_d3d11_pool_frame(const AVCodecContext *codec, void *texture,
                              AVFrame *output, int copy) {
  if (!texture || !codec->hw_frames_ctx || codec->pix_fmt != AV_PIX_FMT_QSV ||
      codec->width <= 0 || codec->height <= 0) {
    return AVERROR(EINVAL);
  }
  AVHWFramesContext *pool = (AVHWFramesContext *)codec->hw_frames_ctx->data;
  if (pool->format != AV_PIX_FMT_QSV || !pool->device_ref || !pool->device_ctx ||
      pool->device_ctx->type != AV_HWDEVICE_TYPE_QSV) {
    return AVERROR(ENOSYS);
  }

  DXGI_FORMAT format;
  switch (pool->sw_format) {
    case AV_PIX_FMT_NV12: format = DXGI_FORMAT_NV12; break;
    case AV_PIX_FMT_P010LE: format = DXGI_FORMAT_P010; break;
    case AV_PIX_FMT_VUYX: format = DXGI_FORMAT_AYUV; break;
    case AV_PIX_FMT_XV30LE: format = DXGI_FORMAT_Y410; break;
    default: return AVERROR(ENOSYS);
  }
  if ((format == DXGI_FORMAT_NV12 || format == DXGI_FORMAT_P010) &&
      ((codec->width | codec->height) & 1)) {
    return AVERROR(EINVAL);
  }

  AVBufferRef *device_ref = NULL;
  AVFrame *view = NULL;
  ID3D11Query *completion = NULL;
  int status = av_hwdevice_ctx_create_derived(
      &device_ref, AV_HWDEVICE_TYPE_D3D11VA, pool->device_ref, 0);
  if (status < 0) goto done;
  AVHWDeviceContext *derived = (AVHWDeviceContext *)device_ref->data;
  AVD3D11VADeviceContext *device = derived->hwctx;
  if (!device || !device->device || !device->device_context || !device->lock || !device->unlock) {
    status = AVERROR(ENOSYS);
    goto done;
  }

  status = av_hwframe_get_buffer(codec->hw_frames_ctx, output, 0);
  if (status < 0) {
    // A fixed QSV pool can return ENOMEM when all its surfaces are in use.
    if (copy && status == AVERROR(ENOMEM) && pool->initial_pool_size > 0) status = AVERROR(EAGAIN);
    goto done;
  }
  view = av_frame_alloc();
  if (!view) {
    status = AVERROR(ENOMEM);
    goto done;
  }
  view->format = AV_PIX_FMT_D3D11;
  status = av_hwframe_map(view, output,
                          AV_HWFRAME_MAP_WRITE | AV_HWFRAME_MAP_OVERWRITE | AV_HWFRAME_MAP_DIRECT);
  if (status < 0) goto done;

  ID3D11Texture2D *source = (ID3D11Texture2D *)texture;
  ID3D11Texture2D *target = (ID3D11Texture2D *)view->data[0];
  uintptr_t slice = (uintptr_t)view->data[1];
  UINT width = (UINT)codec->width;
  UINT height = (UINT)codec->height;
  if (view->format != AV_PIX_FMT_D3D11 || !view->buf[0] ||
      !target || slice > UINT32_MAX ||
      !textures_match(device, source, target, (UINT)slice, width, height, format)) {
    status = AVERROR(ENOSYS);
    goto done;
  }

  D3D11_QUERY_DESC description = {D3D11_QUERY_EVENT, 0};
  HRESULT hr = ID3D11Device_CreateQuery(device->device, &description, &completion);
  if (FAILED(hr) || !completion) {
    status = AVERROR_EXTERNAL;
    goto done;
  }
  if (copy) {
    // Semi-planar formats copy both planes for the same even-aligned region.
    // Packed 4:4:4 formats copy one complete 32-bit value per pixel.
    D3D11_BOX region = {0, 0, 0, width, height, 1};
    device->lock(device->lock_ctx);
    ID3D11DeviceContext_CopySubresourceRegion(
        device->device_context, (ID3D11Resource *)target, (UINT)slice,
        0, 0, 0, (ID3D11Resource *)source, 0, &region);
    ID3D11DeviceContext_End(device->device_context, (ID3D11Asynchronous *)completion);
    ID3D11DeviceContext_Flush(device->device_context);
    device->unlock(device->lock_ctx);
    status = finish_copy(device, completion);
  }

done:
  if (completion) ID3D11Query_Release(completion);
  av_frame_free(&view);
  av_buffer_unref(&device_ref);
  if (status < 0 || !copy) av_frame_unref(output);
  return status;
}

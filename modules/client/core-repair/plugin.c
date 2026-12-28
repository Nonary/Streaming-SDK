// Presenter-owned D3D11 operations shared by the SDK broker and native opt-out.
// The worker supplies bounded timing decisions for the fixed shader passes.
#define COBJMACROS
#include <d3d11.h>
#include <d3dcompiler.h>
#include <stdio.h>
#include <stdlib.h>
#include "../repair_provider.h"
#include "controller.h"
#ifndef M7_REPAIR_BROKER
#define REPAIR_OPEN open_repair
#endif
#include <stddef.h>
#include "m7_repair_shader.h"

typedef struct {
  ID3D11Texture2D *image;
  ID3D11ShaderResourceView *read;
  ID3D11RenderTargetView *write;
} Texture;

typedef struct {
  ID3D11Device *device;
  ID3D11PixelShader *motion, *reconstruct;
  Texture previous, original, field;
  ID3D11Buffer *phase;
  UINT threshold, texture_epoch;
  RepairControl control;
  unsigned seen, candidates, dispatched, skipped, paced, projected;
} Repair;

static void release_texture(Texture *t) {
  if (t->read) ID3D11ShaderResourceView_Release(t->read);
  if (t->write) ID3D11RenderTargetView_Release(t->write);
  if (t->image) ID3D11Texture2D_Release(t->image);
  *t = (Texture){0};
}

static void report(const Repair *p) {
  fprintf(stderr, "[judder] %u drawn, %u paced, %u timing candidates, %u skipped, %u passes (%u forward)\n",
          p->seen, p->paced, p->candidates, p->skipped, p->dispatched, p->projected);
}

static void close_repair(void *context) {
  Repair *p = context;
  close_control(&p->control);
  report(p);
  release_texture(&p->previous);
  release_texture(&p->original);
  if (p->phase) ID3D11Buffer_Release(p->phase);
  release_texture(&p->field);
  if (p->motion) ID3D11PixelShader_Release(p->motion);
  if (p->reconstruct) ID3D11PixelShader_Release(p->reconstruct);
  free(p);
}

static int compile(ID3D11Device *dev, const char *name, ID3D11PixelShader **out) {
  ID3DBlob *code = NULL, *messages = NULL;
  HRESULT hr = D3DCompile(shader, sizeof(shader)-1, "video.hlsl", NULL, NULL,
                          name, "ps_5_0", D3DCOMPILE_ENABLE_STRICTNESS, 0, &code, &messages);
  if (messages) {
    if (FAILED(hr)) fprintf(stderr, "[judder] %s: %s\n", name, (char *)ID3D10Blob_GetBufferPointer(messages));
    ID3D10Blob_Release(messages);
  }
  if (FAILED(hr)) return 0;
  hr = ID3D11Device_CreatePixelShader(dev, ID3D10Blob_GetBufferPointer(code),
                                      ID3D10Blob_GetBufferSize(code), NULL, out);
  ID3D10Blob_Release(code);
  return SUCCEEDED(hr);
}

static void *open_repair(const M7OpenV1 *info) {
  if (!info || info->size < sizeof(M7RepairOpenV1)) return NULL;
  const char *enabled = m7_setting(info->settings, "enabled");
  if (!enabled || strcmp(enabled, "true")) return NULL;
  const M7RepairOpenV1 *session = (const M7RepairOpenV1 *)info;
  uint32_t tolerance = session->interval_tolerance_us;
  if (tolerance < 250 || tolerance > 2000 || tolerance % 250) return NULL;
  Repair *p = calloc(1, sizeof(*p));
  if (!p) return NULL;
  p->device = session->device;
  p->threshold = tolerance;
  D3D11_BUFFER_DESC cb = {.ByteWidth = 16, .BindFlags = D3D11_BIND_CONSTANT_BUFFER};
  if (!p->device || !info->width || !info->height ||
      FAILED(ID3D11Device_CreateBuffer(p->device, &cb, NULL, &p->phase)) ||
      !compile(p->device, "motion", &p->motion) || !compile(p->device, "reconstruct", &p->reconstruct)) {
    close_repair(p);
    return NULL;
  }
  fprintf(stderr, "[judder] FSR Frame Smoothing active, frame interval tolerance %u us\n", p->threshold);
  return p;
}

static int allocate(ID3D11Device *dev, Texture *t, D3D11_TEXTURE2D_DESC d, int writable) {
  release_texture(t);
  d.Usage = D3D11_USAGE_DEFAULT;
  d.CPUAccessFlags = d.MiscFlags = 0;
  d.BindFlags = D3D11_BIND_SHADER_RESOURCE | (writable ? D3D11_BIND_RENDER_TARGET : 0);
  if (FAILED(ID3D11Device_CreateTexture2D(dev, &d, NULL, &t->image))) return 0;
  ID3D11Resource *r = (ID3D11Resource *)t->image;
  return SUCCEEDED(ID3D11Device_CreateShaderResourceView(dev, r, NULL, &t->read)) &&
         (!writable || SUCCEEDED(ID3D11Device_CreateRenderTargetView(dev, r, NULL, &t->write)));
}

static void reset(void *context) {
  Repair *p = context;
  reset_control(&p->control);
}

static int32_t repair(void *context, const M7RepairFrameV1 *f, uint32_t *rtp) {
  Repair *p = context;
  if (!f || f->size < offsetof(M7RepairFrameV1, schedule) || !f->frame || !rtp) return -1;
  if (p->seen && p->seen % 300 == 0) report(p);
  ++p->seen;
  uint32_t last = p->control.rtp;
  ID3D11DeviceContext *ctx = f->context;
  ID3D11Texture2D *back = f->back;
  D3D11_TEXTURE2D_DESC d;
  ID3D11Texture2D_GetDesc(back, &d);
  UINT tile = d.Width > 1920 || d.Height > 1080 ? 32 : 16;
  RepairDecision decision;
  const int allocated = p->previous.image && p->texture_epoch == f->epoch;
  if (!decide(&p->control, f, p->threshold, d.Width, d.Height,
              allocated ? REPAIR_DXGI_READY : REPAIR_DXGI_NEW, &decision)) return -1;
  p->paced += decision.target != 0;
  if (!(decision.flags & COPY_ORIGINAL)) return 0;
  int run = !!(decision.flags & RUN_REPAIR);
  int candidate = !!(decision.flags & CANDIDATE);
  uint32_t phase_rtp = decision.phase;
  p->candidates += candidate;
  p->skipped += candidate && !run;
  UINT cols = (d.Width+tile-1)/tile, rows = (d.Height+tile-1)/tile;
  if (!allocated) {
    if (!allocate(p->device, &p->previous, d, 0) || !allocate(p->device, &p->original, d, 0)) return -1;
    D3D11_TEXTURE2D_DESC grid = d;
    grid.Width = cols;
    grid.Height = rows;
    grid.Format = DXGI_FORMAT_R16G16B16A16_FLOAT;
    if (!allocate(p->device, &p->field, grid, 1)) return -1;
    p->texture_epoch = f->epoch;
  }
  // Retain B before drawing anything over it. Generated pixels and the local
  // overlay can never become inputs for a later reconstruction.
  ID3D11DeviceContext_OMSetRenderTargets(ctx, 0, NULL, NULL);
  ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)p->original.image, (ID3D11Resource *)back);
  ID3D11RenderTargetView *target = f->target;
  if (run) {
    *rtp = phase_rtp;
    float phase[4] = {(float)(phase_rtp - last) / (float)(f->frame->tags[1] - last)};
    ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)p->phase, 0, NULL, phase, 0, 0);
    ID3D11DeviceContext_PSSetConstantBuffers(ctx, 7, 1, &p->phase);
    // The presenter provides the full-screen triangle and clamp sampler.
    ID3D11ShaderResourceView *views[] = {p->previous.read, p->original.read, p->field.read};
    D3D11_VIEWPORT vp = {0, 0, (float)cols, (float)rows, 0, 1};
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &p->field.write, NULL);
    ID3D11DeviceContext_RSSetViewports(ctx, 1, &vp);
    ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 2, views);
    ID3D11DeviceContext_PSSetShader(ctx, p->motion, NULL, 0);
    ID3D11DeviceContext_Draw(ctx, 3, 0);
    vp.Width = (float)d.Width;
    vp.Height = (float)d.Height;
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &target, NULL);
    ID3D11DeviceContext_RSSetViewports(ctx, 1, &vp);
    ID3D11DeviceContext_PSSetShaderResources(ctx, 2, 1, &views[2]);
    ID3D11DeviceContext_PSSetShader(ctx, p->reconstruct, NULL, 0);
    ID3D11DeviceContext_Draw(ctx, 3, 0);
    ID3D11ShaderResourceView *none[3] = {0};
    ID3D11DeviceContext_PSSetShaderResources(ctx, 0, 3, none);
    ID3D11Buffer *empty = NULL;
    ID3D11DeviceContext_PSSetConstantBuffers(ctx, 7, 1, &empty);
    ++p->dispatched;
    p->projected += phase[0] > 1.0f;
  } else {
    ID3D11DeviceContext_OMSetRenderTargets(ctx, 1, &target, NULL);
  }
  Texture tmp = p->previous;
  p->previous = p->original;
  p->original = tmp;
  return run;
}

#ifdef M7_REPAIR_BROKER
const M7MediaV1 *m7_repair_broker(void) {
#else
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
#endif
  static const M7RepairMediaV1 api = {
    .base = {.version = M7_MEDIA_ABI, .size = sizeof(M7RepairMediaV1),
             .id = "core.video-repair.fsr3", .contract = "video-repair/2",
             .open = REPAIR_OPEN, .close = close_repair, .reset = reset},
    .repair = repair
  };
  return &api.base;
}

// Session-owned D3D11 presenter. Correlate feedback by Presentation Manager
// present ID or DXGI PresentCount, never by proximity to CPU enqueue time.
#define COBJMACROS
#include "../../modules/client/dxgi_planning.h"
#include <SDL3/SDL.h>
#include <d3d11.h>
#include <dxgi1_6.h>
#include <libswscale/swscale.h>
#include <libavutil/sha.h>
#include <libavutil/mem.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include "dxgi_blit.h"
#include "dxgi_local.h"
#include "composition.h"
#include "fixed_handoff.h"
#include "dxgi_refresh_estimate.h"
#include "windows_present_mode.h"
#include "timing_hud.h"
#include "../../modules/client/pyro/packets.h"
#include "draw_stage.h"

struct slot {
  uint64_t count;
  uint64_t id, target;
};
typedef struct {
  HDC dc;
  UINT handle;
  LUID luid;
  UINT source;
} OpenDc;
typedef struct {
  UINT handle;
  UINT source;
  BOOLEAN blank;
  UINT line;
} Scan;
typedef LONG(WINAPI *OpenRaster)(OpenDc *);
typedef LONG(WINAPI *GetRaster)(Scan *);
typedef LONG(WINAPI *CloseRaster)(const UINT *);
typedef HRESULT(WINAPI *DisableVirtual)(void);
typedef struct {
  int ten, full, active_hdr, native_hdr, full_range;
  ToneMap tone;
  int planar10_gpu, hdr10_gpu, hdr10_tone_gpu;
  uint64_t next_perf_log;
  int tone_gpu; // 0 not initialized, 1 ready, -1 CPU fallback
  const M7PacingV1 *pace;
  Policy *policy;
  int width,height,vsync,pacing;
  HWND hwnd;
  HMONITOR monitor;
  UINT handle, source, prior;
  LUID luid;
  GetRaster raster;
  CloseRaster closeRaster;
  int output_matched, capable, hz, ullm_rate_limit_hz;
  LONGLONG freq;
  HANDLE timer, admission;
  unsigned planned, waited, adaptive, matched, tagged;
  ID3D11Device *dev;
  ID3D11DeviceContext *ctx;
  ID3D11Query *upload_done;
  unsigned upload_fallbacks;
  Composition *comp;
  IDXGIAdapter *adapter;
  IDXGISwapChain1 *swap;
  ID3D11Texture2D *back;
  struct SwsContext *convert;
  uint8_t *packed;
  VideoBlit blit;
  LocalTexture local;
  DrawStage draws;
  ID3D11RenderTargetView *target;
  UINT out_w, out_h, swap_flags;
  struct slot slots[64];
  uint64_t seen;
  unsigned samples;
  int fps, vrr_requested, vrr_active;
  int one_pending, qualifying, saw_flip, control;
  uint64_t period_us;
  M7FixedHandoff handoff;
  uint64_t direct_frame, last_repair_target;
  int direct_shown; // the planes still hold the last picture drawn from them
  M7RepairHold repair_hold;
  int repair_paced;
  unsigned capped_submits, local_replaced, feedback_fallbacks;
  uint8_t layout[6];
  TimingHud hud;
  unsigned epoch;
  PresentationTiming timing;
} Presenter;
static uint64_t micros(Presenter *p, LONGLONG q) {
  return (q / p->freq) * 1000000ULL + (q % p->freq) * 1000000ULL / p->freq;
}
static uint64_t clock_us(Presenter *p) {
  LARGE_INTEGER q;
  QueryPerformanceCounter(&q);
  return micros(p, q.QuadPart);
}
static int same_luid(LUID a, LUID b) {
  return a.LowPart == b.LowPart && a.HighPart == b.HighPart;
}
// Require one active physical output for the exact GDI source. Cloned or
// stale mappings cannot authorize an unsynchronized flip.
static int unique_path(Presenter *p) {
  UINT n = 0, m = 0;
  if (GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &n, &m) !=
          ERROR_SUCCESS ||
      n > 32 || m > 128)
    return 0;
  DISPLAYCONFIG_PATH_INFO paths[32];
  DISPLAYCONFIG_MODE_INFO modes[128];
  if (QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &n, paths, &m, modes, NULL) !=
      ERROR_SUCCESS)
    return 0;
  unsigned same = 0, valid = 0;
  for (UINT i = 0; i < n; i++) {
    DISPLAYCONFIG_PATH_INFO *q = paths + i;
    if (same_luid(q->sourceInfo.adapterId, p->luid) &&
        q->sourceInfo.id == p->source) {
      same++;
      UINT idx = q->targetInfo.modeInfoIdx;
      if (q->targetInfo.targetAvailable && idx < m &&
          modes[idx].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET &&
          modes[idx].targetMode.targetVideoSignalInfo.vSyncFreq.Numerator &&
          modes[idx].targetMode.targetVideoSignalInfo.vSyncFreq.Denominator)
        {
          DISPLAYCONFIG_RATIONAL hz = modes[idx].targetMode.targetVideoSignalInfo.vSyncFreq;
          p->period_us = (1000000ULL * hz.Denominator + hz.Numerator/2) / hz.Numerator;
          valid++;
        }
    }
  }
  return same == 1 && valid == 1;
}
static void init_raster(Presenter *p, IDXGIAdapter *a) {
  MONITORINFOEXW mi = {0};
  mi.cbSize = sizeof(mi);
  p->monitor = MonitorFromWindow(p->hwnd, MONITOR_DEFAULTTONULL);
  if (!GetMonitorInfoW(p->monitor, (MONITORINFO *)&mi))
    return;
  DEVMODEW dm = {0};
  dm.dmSize = sizeof(dm);
  if (EnumDisplaySettingsW(mi.szDevice, ENUM_CURRENT_SETTINGS, &dm))
    p->hz = dm.dmDisplayFrequency;
  DisableVirtual disable = (DisableVirtual)(uintptr_t)GetProcAddress(
      GetModuleHandleW(L"dxgi.dll"), "DXGIDisableVBlankVirtualization");
  int physical_blank = disable && disable() == S_OK;
  HMODULE g = GetModuleHandleW(L"gdi32.dll");
  OpenRaster open =
      (OpenRaster)(uintptr_t)GetProcAddress(g, "D3DKMTOpenAdapterFromHdc");
  p->raster = (GetRaster)(uintptr_t)GetProcAddress(g, "D3DKMTGetScanLine");
  p->closeRaster =
      (CloseRaster)(uintptr_t)GetProcAddress(g, "D3DKMTCloseAdapter");
  if (!open || !p->raster || !p->closeRaster)
    return;
  OpenDc dc = {0};
  dc.dc = CreateDCW(mi.szDevice, mi.szDevice, NULL, NULL);
  if (!dc.dc)
    return;
  LONG status = open(&dc);
  DeleteDC(dc.dc);
  if (status)
    return;
  p->handle = dc.handle;
  p->source = dc.source;
  p->luid = dc.luid;
  DXGI_ADAPTER_DESC desc;
  if (FAILED(IDXGIAdapter_GetDesc(a, &desc)) ||
      !same_luid(desc.AdapterLuid, p->luid) || !unique_path(p))
    return;
  p->output_matched = 1;
  p->capable = physical_blank;
}
static int blank_now(Presenter *p) {
  if (!p->capable || !p->prior ||
      MonitorFromWindow(p->hwnd, MONITOR_DEFAULTTONULL) != p->monitor)
    return 0;
  DXGI_FRAME_STATISTICS st = {0};
  if (IDXGISwapChain1_GetFrameStatistics(p->swap, &st) != S_OK ||
      st.PresentCount != p->prior || !unique_path(p))
    return 0;
  Scan r = {p->handle, p->source, 0, 0};
  uint64_t start = clock_us(p);
  return !p->raster(&r) && r.blank && clock_us(p) - start <= 250;
}
int ml_dxgi_vrr_active(Presenter *p) { return p->vrr_active; }
int ml_dxgi_ullm_rate_limit_hz(Presenter *p) { return p->ullm_rate_limit_hz; }
int ml_dxgi_composition_active(Presenter *p) { return p->comp != NULL; }
static void init_fixed_timing(Presenter *p) {
  p->timing.fixed.mode = p->one_pending ? (p->qualifying ? M7_SYNC_WARMUP : M7_SYNC_ULLM) :
      p->control ? M7_SYNC_CONTROL : p->vsync && !p->comp && !p->vrr_active ? M7_SYNC_DXGI : M7_SYNC_NONE;
  p->timing.fixed.period_us = (uint32_t)p->period_us;
}
void ml_dxgi_reset(Presenter *p) {
  // A decoder epoch is not an OS display confirmation. Leave the previous
  // ID gated even when its obsolete trace correlation is discarded.
  if (p->comp && !p->one_pending) ml_comp_cancel(p->comp);
  p->handoff.flip = 0;
  p->last_repair_target = 0;
  p->repair_hold = (M7RepairHold){0};
  p->repair_paced = 0;
  draw_stage_reset(&p->draws);
#ifdef M7_SESSION_HOOKS
  extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
  m7_presentation(0, clock_us(p), 0, 4, 0, 0);
#endif
  if (p->pace) p->pace->reset(p->policy);
  memset(p->slots, 0, sizeof(p->slots));
  p->prior = 0;
  p->seen = 0;
  memset(&p->timing, 0, sizeof(p->timing));
  init_fixed_timing(p);
  ++p->epoch;
}
static void drop_target(Presenter *p) {
  if (p->target) { ID3D11RenderTargetView_Release(p->target); p->target = NULL; }
  if (p->back) { ID3D11Texture2D_Release(p->back); p->back = NULL; }
}
static HRESULT bind_target(Presenter *p) {
  HRESULT hr = IDXGISwapChain1_GetBuffer(p->swap, 0, &IID_ID3D11Texture2D, (void **)&p->back);
  if (FAILED(hr)) return hr;
  return ID3D11Device_CreateRenderTargetView(p->dev, (ID3D11Resource *)p->back, NULL, &p->target);
}
// Must run before SDL creates the HWND; SDL can otherwise select a
// DPI-virtualized fullscreen mode even with a physical-size stream request.
void ml_dxgi_prepare_window(void) {
  typedef BOOL (WINAPI *SetProcessDpi)(HANDLE);
  typedef HANDLE (WINAPI *SetThreadDpi)(HANDLE);
  HMODULE u = GetModuleHandleW(L"user32.dll");
  SetProcessDpi process = (SetProcessDpi)(uintptr_t)GetProcAddress(u, "SetProcessDpiAwarenessContext");
  SetThreadDpi thread = (SetThreadDpi)(uintptr_t)GetProcAddress(u, "SetThreadDpiAwarenessContext");
  HANDLE pmv2 = (HANDLE)(intptr_t)-4;
  if (process) process(pmv2); // Already set by a manifest is also fine.
  if (thread) thread(pmv2);
}
static HRESULT size_target(Presenter *p) {
  RECT r;
  if (!GetClientRect(p->hwnd, &r)) return E_FAIL;
  UINT w = r.right - r.left, h = r.bottom - r.top;
  if (!w || !h || IsIconic(p->hwnd)) return DXGI_STATUS_OCCLUDED;
  if (w == p->out_w && h == p->out_h) return S_OK;
  ID3D11DeviceContext_OMSetRenderTargets(p->ctx, 0, NULL, NULL);
  drop_target(p);
  HRESULT hr;
  if (p->comp) hr = ml_comp_resize(p->comp, w, h);
  else {
    hr = IDXGISwapChain1_ResizeBuffers(p->swap, 0, w, h, DXGI_FORMAT_UNKNOWN, p->swap_flags);
    if (FAILED(hr)) return hr;
    hr = bind_target(p);
  }
  if (FAILED(hr)) return hr;
  p->out_w = w; p->out_h = h;
  ml_dxgi_reset(p);
  fprintf(stderr, "[display] resized %s render target %ux%u\n", p->comp ? "composition" : "DXGI", w, h);
  return S_OK;
}
void ml_dxgi_close(Presenter *p) {
  if (!p)
    return;
  if (p->one_pending)
    fprintf(stderr,"[handoff] %u one-pending presents, %u local replacements/discards, %u feedback fallbacks\n",
            p->capped_submits, p->local_replaced, p->feedback_fallbacks);
  if (p->planned)
    fprintf(stderr,
            "[pacing] provider plans %u, RTP-tagged %u, deadline waits %u, guarded "
            "DXGI presents %u, matched OS feedback %u\n",
            p->planned, p->tagged, p->waited, p->adaptive, p->matched);
  if (p->handle)
    p->closeRaster(&p->handle);
  if (p->timer)
    CloseHandle(p->timer);
  if (p->admission)
    CloseHandle(p->admission);
  if (p->ctx) ID3D11DeviceContext_ClearState(p->ctx);
  drop_target(p);
  if (p->comp) ml_comp_close(p->comp);
  if (p->adapter) IDXGIAdapter_Release(p->adapter);
  hud_close(&p->hud);
  if (p->policy) p->pace->close(p->policy);
  local_close(&p->local);
  blit_close(&p->blit);
  draw_stage_close(&p->draws);
  if (p->upload_done)
    ID3D11Query_Release(p->upload_done);
  if (p->swap)
    IDXGISwapChain1_Release(p->swap);
  if (p->ctx)
    ID3D11DeviceContext_Release(p->ctx);
  if (p->dev)
    ID3D11Device_Release(p->dev);
  sws_freeContext(p->convert);
  free(p->packed);
  free(p);
}
static int colour(Presenter *p, int hdr) {
  if (hdr && !p->ten)
    return 0;
  int native = 0;
  if (p->comp) {
    HMONITOR monitor = MonitorFromWindow(p->hwnd, MONITOR_DEFAULTTONULL);
    for (UINT i = 0; hdr; ++i) {
      IDXGIOutput *out = NULL;
      IDXGIOutput6 *out6 = NULL;
      DXGI_OUTPUT_DESC1 desc;
      if (FAILED(IDXGIAdapter_EnumOutputs(p->adapter, i, &out))) break;
      if (SUCCEEDED(IDXGIOutput_QueryInterface(out, &IID_IDXGIOutput6, (void **)&out6))) {
        native = SUCCEEDED(IDXGIOutput6_GetDesc1(out6, &desc)) && desc.Monitor == monitor &&
                 desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        IDXGIOutput6_Release(out6);
      }
      IDXGIOutput_Release(out);
      if (native) break;
    }
    native = native && SUCCEEDED(ml_comp_color(p->comp, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020));
    if (!native && FAILED(ml_comp_color(p->comp, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709))) return 0;
  } else {
    IDXGISwapChain3 *s = NULL;
    if (FAILED(IDXGISwapChain1_QueryInterface(p->swap, &IID_IDXGISwapChain3,
                                              (void **)&s)))
      return 0;
    DXGI_COLOR_SPACE_TYPE pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
    UINT flags = 0;
    if (hdr) {
      IDXGIOutput *o = NULL;
      IDXGIOutput6 *o6 = NULL;
      DXGI_OUTPUT_DESC1 d;
      if (SUCCEEDED(IDXGISwapChain1_GetContainingOutput(p->swap, &o))) {
        if (SUCCEEDED(IDXGIOutput_QueryInterface(o, &IID_IDXGIOutput6,
                                                 (void **)&o6))) {
          native =
              SUCCEEDED(IDXGIOutput6_GetDesc1(o6, &d)) && d.ColorSpace == pq;
          IDXGIOutput6_Release(o6);
        }
        IDXGIOutput_Release(o);
      }
      native =
          native &&
          SUCCEEDED(IDXGISwapChain3_CheckColorSpaceSupport(s, pq, &flags)) &&
          (flags & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT);
    }
    HRESULT hr = IDXGISwapChain3_SetColorSpace1(
        s, native ? pq : DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
    IDXGISwapChain3_Release(s);
    if (FAILED(hr))
      return 0;
  }
  const int *c = sws_getCoefficients(hdr ? SWS_CS_BT2020 : SWS_CS_ITU709);
  if (sws_setColorspaceDetails(p->convert, c, p->full_range, c, 1, 0, 65536, 65536) < 0)
    return 0;
  p->hud.source_hdr=hdr; p->hud.ten_bit=p->ten; p->hud.full_chroma=p->full;
  p->active_hdr = hdr;
  p->native_hdr = native;
  if (hdr && !native && !p->tone_gpu) {
    tone_init(&p->tone);
    HRESULT hr = blit_open_tone(&p->blit, p->dev, &p->tone);
    p->tone_gpu = SUCCEEDED(hr) ? 1 : -1;
    if (FAILED(hr)) fprintf(stderr, "[colour] GPU tone mapping unavailable (0x%08lx); using CPU\n", (unsigned long)hr);
  }
  int *hdr_planar = native ? &p->hdr10_gpu : &p->hdr10_tone_gpu;
  if (hdr && p->planar10_gpu && !*hdr_planar && (native || p->tone_gpu == 1)) {
    HRESULT hr = blit_open_hdr10(&p->blit, p->dev, !native);
    *hdr_planar = SUCCEEDED(hr) ? 1 : -1;
    if (FAILED(hr)) fprintf(stderr, "[colour] planar HDR shader unavailable (0x%08lx); using CPU YUV conversion\n", (unsigned long)hr);
  }
  fprintf(stderr, "[colour] %s%s\n",
          hdr ? (native ? "HDR10 PQ to HDR display"
                        : p->tone_gpu == 1 ? "HDR10 PQ GPU tone-mapped to SDR display"
                                           : "HDR10 PQ CPU tone-mapped to SDR display")
              : "BT.709 SDR",
          (hdr ? *hdr_planar == 1 : p->planar10_gpu) ? ", GPU 10-bit conversion" : "");
  return 1;
}
static void hud_stats(void *ctx,uint64_t now,M7StreamStats *stream,M7CaptureStats *capture,
                      M7CompactText *compact,char *text,size_t size,const void **picture) {
  Presenter *p=ctx;
  M7DxgiPanel panel = m7_dxgi_read_panel(p->pace,p->policy,now,text,size,picture != NULL);
  *capture = panel.capture;
  ml_stats_read(now,stream);
  int32_t flip_delay = p->comp && p->vrr_active ? m7_vrr_submit_to_flip(&p->timing.fixed,now) : -1;
  // Only replace HUD values. The timing feed keeps the coverage budget.
  if (p->vrr_active) m7_pacing_effective_plan(p->pace,p->policy,&panel.stats);
  M7PacingScore score = {0};
  ml_stats_compact_score(&panel.stats,m7_pacing_score(p->pace,p->policy,now,&score) ? &score : NULL,
                         NULL,capture,panel.have_window ? &panel.window : NULL,flip_delay,compact);
  if (p->one_pending) snprintf(compact->policy,sizeof compact->policy,"Fixed ULLM: %s\n",
      p->qualifying ? "waiting for matched flips" : "one pending frame maximum");
  if (p->control) snprintf(compact->policy,sizeof compact->policy,"Fixed Composition control (no display gate)\n");
  M7RepaintStats repaint = ml_stats_repaint();
  if (repaint.submitted && m7_pacing_has_repaint_stats(p->pace))
    p->pace->repaint_stats(p->policy,&repaint);
  ml_stats_append_repaint(compact->policy,sizeof compact->policy,&repaint,0);
  ml_stats_append_repaint(text,size,&repaint,1);
  if (picture) *picture = panel.defer_graph ? p->pace->capture_graph(p->policy,now) : panel.picture;
}
static const void *hud_capture(void *ctx,uint64_t now) {
  Presenter *p = ctx;
  return p->pace->capture_graph(p->policy, now);
}
void ml_dxgi_bind_hud(Presenter *p, M7HudFormatV1 format) {
  p->hud.format = format;
}
typedef int (*ChooseMode)(void *policy, const int32_t caps[9], uint8_t result[3]);

Presenter *ml_dxgi_open(SDL_Window *win, int fmt, int hdr, const M7PacingV1 *pace, const int32_t *settings,int fixed_budget,unsigned W,unsigned H,int fps,int vsync,int pacing,int ultra_low_latency,const uint8_t layout[6],const void *font,unsigned font_len,
                        void *policy, ChooseMode choose) {
  HWND hwnd = SDL_GetPointerProperty(SDL_GetWindowProperties(win), SDL_PROP_WINDOW_WIN32_HWND_POINTER, NULL);
  if (!hwnd)
    return NULL;
  Presenter *p = calloc(1, sizeof(*p));
  if (!p)
    return NULL;
  p->pace = pace;
  memcpy(p->layout, layout, sizeof(p->layout));
  p->hud.source=p; p->hud.read=hud_stats; p->hud.capture=pace ? hud_capture : NULL; p->hud.graph=pace ? pace->draw_graph : NULL;
  p->hud.font_data=font; p->hud.font_len=font_len;
  p->hud.stream_w=W; p->hud.stream_h=H;
  p->hud.codec=fmt&15 ? "H.264" : fmt&0xf00 ? "HEVC" : fmt&0xf000 ? "AV1" : "PyroWave";
  p->width=W;p->height=H;p->vsync=vsync;p->pacing=vsync && pacing;
  IDXGIDevice *dx = NULL;
  IDXGIAdapter *adapter = NULL;
  IDXGIFactory2 *factory = NULL;
  HRESULT hr;
#define CHECK(expr)                                                            \
  if (FAILED(hr = (expr)))                                                     \
  goto end
  p->fps = fps; p->vrr_requested = settings ? settings[0] : !ultra_low_latency;
  const int want_vrr = pace && p->vrr_requested;
  UINT device_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
  if ((!want_vrr && !(pace && vsync && ultra_low_latency)) || FAILED(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, device_flags, NULL, 0,
                                           D3D11_SDK_VERSION, &p->dev, NULL, &p->ctx)))
    CHECK(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_HARDWARE, NULL, 0, NULL, 0,
                          D3D11_SDK_VERSION, &p->dev, NULL, &p->ctx));
  CHECK(ID3D11Device_QueryInterface(p->dev, &IID_IDXGIDevice, (void **)&dx));
  CHECK(IDXGIDevice_GetAdapter(dx, &adapter));
  CHECK(IDXGIAdapter_GetParent(adapter, &IID_IDXGIFactory2, (void **)&factory));
  p->hwnd = hwnd;
  LARGE_INTEGER freq;
  QueryPerformanceFrequency(&freq);
  p->freq = freq.QuadPart;
  init_raster(p, adapter);
  IDXGIFactory5 *f5 = NULL;
  BOOL tearing = FALSE;
  if (SUCCEEDED(IDXGIFactory2_QueryInterface(factory, &IID_IDXGIFactory5,
                                             (void **)&f5))) {
    if (FAILED(IDXGIFactory5_CheckFeatureSupport(
            f5, DXGI_FEATURE_PRESENT_ALLOW_TEARING, &tearing, sizeof(tearing))))
      tearing = FALSE;
    IDXGIFactory5_Release(f5);
  }
  const int guarded = p->capable;
  p->control = ultra_low_latency == M7_COMPOSITION_CONTROL;
  const char *composition = getenv("MOONLIGHT_VRR_COMPOSITION");
  const int allow_composition = !composition || strcmp(composition, "0") != 0;
  const int32_t caps[9] = {want_vrr, pace ? ultra_low_latency : M7_ULLM_OFF, !!vsync, !!tearing,
                           !!p->output_matched, !!guarded, allow_composition, fps, p->hz};
  uint8_t choice[3];
  if (!choose || !choose(policy, caps, choice) || choice[0] > M7_COMPOSITION_FIXED ||
      choice[1] > M7_DXGI_VRR_TEARING || choice[2] > 1) {
    hr = E_FAIL;
    goto end;
  }
  // A worker can select only paths qualified by this output and user settings.
  for (int i = 0; i < 2; ++i) {
    M7PresentMode m = (M7PresentMode)choice[i];
    if (m == M7_DXGI_FIXED) continue;
    if (!p->output_matched || fps <= 0 || fps > p->hz ||
        (m7_mode_uses_vrr(m) && !(want_vrr && tearing)) ||
        (m == M7_DXGI_VRR_TEARING ? vsync : !vsync) ||
        (m == M7_DXGI_VRR_GUARDED && !guarded) ||
        (m == M7_COMPOSITION_VRR && (!allow_composition || fps >= p->hz)) ||
        (m == M7_COMPOSITION_FIXED && (!allow_composition || !pace || !ultra_low_latency))) {
      hr = E_FAIL;
      goto end;
    }
  }
  p->ullm_rate_limit_hz = choice[2] ? p->hz : 0;
  M7PresentMode mode = (M7PresentMode)choice[0];
  DXGI_SWAP_CHAIN_DESC1 desc = {0};
  RECT client;
  if (!GetClientRect(p->hwnd, &client) || client.right <= client.left || client.bottom <= client.top) {
    hr = E_FAIL;
    goto end;
  }
  desc.Width = p->out_w = client.right - client.left;
  desc.Height = p->out_h = client.bottom - client.top;
  p->ten = !!(fmt & 0xcaa00);
  p->full = !!(fmt & 0xacc04);
  desc.Format = p->ten ? DXGI_FORMAT_R10G10B10A2_UNORM : DXGI_FORMAT_R8G8B8A8_UNORM;
  desc.SampleDesc.Count = 1;
  desc.BufferUsage = DXGI_USAGE_RENDER_TARGET_OUTPUT;
  // As in Moonlight Qt: room for the default queue, the render target and a
  // buffer retained by DWM. Two buffers starve this path on Radeon outputs.
  desc.BufferCount = 5;
  desc.SwapEffect = DXGI_SWAP_EFFECT_FLIP_DISCARD;
  desc.Scaling = DXGI_SCALING_STRETCH;
  desc.AlphaMode = DXGI_ALPHA_MODE_UNSPECIFIED;
  if (mode == M7_COMPOSITION_VRR || mode == M7_COMPOSITION_FIXED) {
    hr = ml_comp_open(p->dev, p->hwnd, desc.Format, desc.Width, desc.Height, &p->comp);
    if (FAILED(hr)) {
      fprintf(stderr, "[pacing] composition unavailable (0x%08lx); using DXGI fallback\n", (unsigned long)hr);
      mode = (M7PresentMode)choice[1];
    }
  }
  if (p->control && (!p->comp || mode != M7_COMPOSITION_FIXED)) {
    fprintf(stderr, "[display] fixed Composition control unavailable; refusing mismatched comparison\n");
    hr = E_FAIL;
    goto end;
  }
  if (p->comp) {
    p->adapter = adapter;
    IDXGIAdapter_AddRef(adapter);
    p->capable = 1;
    fprintf(stderr, "[display] %s: Windows compositional swapchain (IPresentationManager, timed presents)\n",
            mode == M7_COMPOSITION_VRR ? "VRR" : "fixed refresh");
  } else {
    if (mode == M7_DXGI_VRR_GUARDED) {
      D3D11_QUERY_DESC event = {D3D11_QUERY_EVENT, 0};
      if (FAILED(ID3D11Device_CreateQuery(p->dev, &event, &p->upload_done)))
        mode = M7_DXGI_FIXED;
    }
    p->capable = mode != M7_DXGI_FIXED;
    desc.Flags = ((p->capable || !vsync) && tearing) ? DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING : 0;
    if (mode == M7_DXGI_VRR_GUARDED)
      desc.Flags |= DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    hr = IDXGIFactory2_CreateSwapChainForHwnd(factory, (IUnknown *)p->dev,
                                            p->hwnd, &desc, NULL, NULL, &p->swap);
    if (FAILED(hr) && (desc.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT)) {
      desc.Flags &= ~DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
      CHECK(IDXGIFactory2_CreateSwapChainForHwnd(factory, (IUnknown *)p->dev,
                                                p->hwnd, &desc, NULL, NULL, &p->swap));
    } else if (FAILED(hr)) goto end;
    p->swap_flags = desc.Flags;
    if (desc.Flags & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT) {
      IDXGISwapChain2 *waitable = NULL;
      if (SUCCEEDED(IDXGISwapChain1_QueryInterface(p->swap, &IID_IDXGISwapChain2, (void **)&waitable))) {
        if (SUCCEEDED(IDXGISwapChain2_SetMaximumFrameLatency(waitable, 2)))
          p->admission = IDXGISwapChain2_GetFrameLatencyWaitableObject(waitable);
        IDXGISwapChain2_Release(waitable);
      }
    }
    CHECK(IDXGIFactory2_MakeWindowAssociation(factory, p->hwnd, DXGI_MWA_NO_WINDOW_CHANGES));
    CHECK(bind_target(p));
    fprintf(stderr, "[display] DXGI flip-discard (%s%s)\n",
            mode == M7_DXGI_VRR_GUARDED ? "guarded VRR" :
            mode == M7_DXGI_VRR_TEARING ? "VRR, V-Sync off" : "standard",
            p->admission ? ", waitable" : "");
  }
  p->vrr_active = m7_mode_uses_vrr(mode);
  if (p->control)
    fprintf(stderr, "[display] fixed Composition control: provider slot planner, no display gate\n");
  else if (ultra_low_latency)
    fprintf(stderr, "[display] Ultra Low Latency: %s\n", p->comp ? "scheduled Composition active" : p->vrr_active ?
            "unavailable; using VRR without scheduled Composition" : "unavailable; using normal presentation");
  CHECK(blit_open(&p->blit, p->dev, W, H, desc.Format));
  if (p->ten) {
    HRESULT shader = blit_open_planar10(&p->blit, p->dev, W, H, p->full);
    p->planar10_gpu = SUCCEEDED(shader);
    if (!p->planar10_gpu) fprintf(stderr, "[colour] 10-bit planar GPU conversion unavailable (0x%08lx); using CPU\n", (unsigned long)shader);
  }
  fprintf(stderr, "[display] D3D11 shader draw; stream %ux%u, window client %ux%u, swapchain %ux%u, format %u, %u buffers\n",
          W, H, p->out_w, p->out_h, desc.Width, desc.Height, desc.Format, desc.BufferCount);
  // Only an effective VRR session uses its profile to score host cadence.
  ml_stats_start(ml_frame_clock(), p->vrr_active ? settings : NULL);
  p->pacing = pace && p->pacing && (!p->capable || p->control);
  if (pace) {
    int fixed_options = (p->pacing ? M7_FIXED_PACING : 0) | M7_ACCEPTS_DXGI_PRESENT_WINDOW | M7_ACCEPTS_CAPTURE_BOUNDS;
    if (mode == M7_COMPOSITION_FIXED && !p->control && p->period_us) {
      fixed_options |= M7_FIXED_ONE_PENDING;
      p->one_pending = p->qualifying = 1;
      fprintf(stderr,"[handoff] fixed-refresh ULLM; qualifying synchronized Composition, period %llu us\n", (unsigned long long)p->period_us);
    }
    if (fixed_budget) fixed_options |= M7_FIXED_BUFFER_TIME;
    p->policy = pace->open(fps, p->hz, p->vrr_active, p->comp != NULL, vsync, fixed_options, settings);
    if (!p->policy) { hr = E_OUTOFMEMORY; goto end; }
    pace->capture_reader(p->policy, ml_capture_clock);
  }
  init_fixed_timing(p);
  p->timer = CreateWaitableTimerExW(NULL, NULL, 2, TIMER_ALL_ACCESS);
  if (!p->timer) p->timer = CreateWaitableTimerW(NULL, FALSE, NULL);
  fprintf(
      stderr,
      "[pacing] %s: %d Hz, adaptive eligible %d\n",
      pace ? "session pacing provider" : "no pacing provider", p->hz, p->vrr_active);
  p->packed = malloc(W * H * 4);
  p->convert = sws_getContext(
      W, H,
      p->ten ? (p->full ? AV_PIX_FMT_YUV444P10LE : AV_PIX_FMT_YUV420P10LE)
             : (p->full ? AV_PIX_FMT_YUV444P : AV_PIX_FMT_YUV420P),
      W, H, p->ten ? AV_PIX_FMT_X2BGR10LE : AV_PIX_FMT_RGBA, SWS_BILINEAR, NULL,
      NULL, NULL);
  if (!p->convert || !p->packed) {
    hr = E_OUTOFMEMORY;
    goto end;
  }
  if (!colour(p, hdr))
    hr = E_FAIL;
end:
  if (factory)
    IDXGIFactory2_Release(factory);
  if (adapter)
    IDXGIAdapter_Release(adapter);
  if (dx)
    IDXGIDevice_Release(dx);
  if (FAILED(hr)) {
    fprintf(stderr, "[dxgi] open HRESULT 0x%08lx\n", (unsigned long)hr);
    ml_dxgi_close(p);
    return NULL;
  }
  return p;
}
void ml_dxgi_poll(Presenter *p) {
  if (p->comp) {
    for (unsigned i = 0; i < 64; ++i) {
      uint64_t os_id = 0, display_us = 0;
      LUID adapter; UINT source;
      int kind = ml_comp_stat(p->comp, &os_id, &display_us, &adapter, &source);
      if (!kind) break;
      if (kind != 2 || !os_id || os_id <= p->seen || !p->handle ||
          !same_luid(p->luid, adapter) || source != p->source ||
          MonitorFromWindow(p->hwnd, MONITOR_DEFAULTTONULL) != p->monitor) continue;
      struct slot entry = p->slots[os_id % 64];
      uint64_t now = clock_us(p);
      // Keep admission independent of the graph ring: resetting a decoder
      // epoch must neither free an outstanding ID nor strand its confirmation.
      int confirmed = p->one_pending && m7_handoff_confirm(&p->handoff, os_id, display_us, now);
      if (confirmed && p->qualifying) {
        p->qualifying = 0;
        p->timing.fixed.mode = M7_SYNC_ULLM;
        fprintf(stderr,"[handoff] latest present confirmed; one-pending pacing active\n");
      }
      if (entry.count != os_id || !display_us || display_us > now || now - display_us > 100000) continue;
      if (display_us <= p->timing.last_flip) continue;
      if (p->vrr_active || p->control || confirmed || p->qualifying) {
        int matched = m7_fixed_match(&p->timing.fixed,entry.id,os_id,display_us,now);
        if (p->vrr_active) {
          if (!matched) continue;
          m7_vrr_observe_flip(&p->timing,entry.target,display_us);
        }
      }
      if (p->one_pending) p->saw_flip = 1;
      timing_interval(&p->timing.flip, &p->timing.last_flip, display_us);
      if (entry.target) timing_record(&p->timing.error, display_us, (int64_t)display_us - (int64_t)entry.target);
      p->seen = os_id;
#ifdef M7_SESSION_HOOKS
      extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
      m7_presentation(entry.id, display_us, now, 1, 0, 0);
#endif
      if (p->pace) p->pace->displayed(p->policy, entry.id, display_us, now);
      if (++p->matched <= 3) fprintf(stderr, "[composition] independent flip present %llu -> frame %llu, display QPC %llu us\n",
          (unsigned long long)os_id, (unsigned long long)entry.id, (unsigned long long)display_us);
    }
    return;
  }
  DXGI_FRAME_STATISTICS s = {0};
  HRESULT r = IDXGISwapChain1_GetFrameStatistics(p->swap, &s);
  if (r == DXGI_ERROR_FRAME_STATISTICS_DISJOINT) {
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(0, clock_us(p), 0, 4, 0, 0);
#endif
    if (p->pace) p->pace->disjoint(p->policy);
    memset(p->slots, 0, sizeof(p->slots));
    p->timing.fixed = (M7FixedHistory){0};
    init_fixed_timing(p);
    return;
  }
  if (r != S_OK || !s.PresentCount || s.PresentCount == p->seen ||
      s.SyncQPCTime.QuadPart <= 0)
    return;
  struct slot entry = p->slots[s.PresentCount % 64];
  if (entry.count == s.PresentCount) {
    p->seen = s.PresentCount;
    p->matched++;
    uint64_t qpc = micros(p,s.SyncQPCTime.QuadPart), now = clock_us(p);
    if (p->timing.fixed.mode == M7_SYNC_DXGI) {
      const M7FixedFrame *frame = &p->timing.fixed.frames[entry.id % HUD_N];
      uint64_t estimate = m7_project_refresh(frame->submitted,qpc,s.PresentRefreshCount,s.SyncRefreshCount,now,p->hz);
      m7_fixed_match(&p->timing.fixed,entry.id,s.PresentCount,estimate,now);
    }
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(entry.id, qpc, now, 2, s.PresentRefreshCount, s.SyncRefreshCount);
#endif
    if (p->pace) p->pace->feedback(p->policy,entry.id,qpc,s.PresentRefreshCount,s.SyncRefreshCount,now);
    if (p->samples++ < 3)
      fprintf(stderr,
              "[dxgi] frame %llu present-count %u refresh-count %u sync-QPC "
              "%lld (OS refresh reference)\n",
              (unsigned long long)entry.id, s.PresentCount,
              s.PresentRefreshCount, (long long)s.SyncQPCTime.QuadPart);
  }
}
// Polling this never enqueues a frame. Reconnect/resize, slow statistics or
// a busy decoder must not manufacture a confirmation on the same manager.
void ml_dxgi_wait_handoff(Presenter *p) {
  if (p->comp && p->one_pending && p->handoff.pending) ml_comp_wait_stats(p->comp);
}
HRESULT ml_dxgi_handoff_ready(Presenter *p) {
  if (!p->one_pending || !p->handoff.pending) return S_OK;
  // Warm up synchronized, as in the physical fixture: the first composed
  // picture alone may never yield independent statistics. Once any valid
  // match appears, drain to the newest accepted ID before enabling the cap.
  if (p->qualifying && !p->saw_flip) return S_OK;
  ml_dxgi_poll(p);
  if (!p->handoff.pending) return S_OK;
  if (clock_us(p) - p->handoff.submitted < M7_HANDOFF_STALE_US) return S_FALSE;
  fprintf(stderr,"[handoff] no matched flip for present %llu; replacing manager for synchronized ASAP fallback\n", (unsigned long long)p->handoff.pending);
  ++p->feedback_fallbacks;
  ID3D11DeviceContext_OMSetRenderTargets(p->ctx, 0, NULL, NULL);
  drop_target(p);
  ml_comp_close(p->comp); p->comp = NULL;
  // No new handoff on the unconfirmed manager. Startup / overlays can
  // temporarily prevent independent flip; let the new surface qualify.
  HRESULT hr = ml_comp_open(p->dev, p->hwnd, p->ten ? DXGI_FORMAT_R10G10B10A2_UNORM : DXGI_FORMAT_R8G8B8A8_UNORM,
                            p->out_w, p->out_h, &p->comp);
  if (FAILED(hr)) return hr;
  if (!colour(p,p->active_hdr)) return E_FAIL;
  p->handoff = (M7FixedHandoff){0}; p->qualifying = 1; p->saw_flip = 0;
  ml_dxgi_reset(p);
  return S_OK;
}
// Diagnostic demo only: Map synchronizes with CopyResource and disturbs timing.
// Compare visible bytes, not driver-specific row padding. Never store pixels.
static HRESULT check_upload(Presenter *p, UINT sequence) {
  D3D11_TEXTURE2D_DESC d;
  ID3D11Texture2D_GetDesc(p->back, &d);
  if (d.Width != (UINT)p->width || d.Height != (UINT)p->height) {
    fprintf(stderr, "[upload-check] byte comparison requires a 1:1 window, got %ux%u for %dx%d video\n",
            d.Width, d.Height, p->width, p->height);
    return E_INVALIDARG;
  }
  d.Usage = D3D11_USAGE_STAGING;
  d.BindFlags = d.MiscFlags = 0;
  d.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
  ID3D11Texture2D *staging = NULL;
  HRESULT hr = ID3D11Device_CreateTexture2D(p->dev, &d, NULL, &staging);
  if (FAILED(hr)) return hr;
  ID3D11DeviceContext_CopyResource(p->ctx, (ID3D11Resource *)staging, (ID3D11Resource *)p->back);
  D3D11_MAPPED_SUBRESOURCE m;
  hr = ID3D11DeviceContext_Map(p->ctx, (ID3D11Resource *)staging, 0, D3D11_MAP_READ, 0, &m);
  if (SUCCEEDED(hr)) {
    const size_t pitch = (size_t)d.Width * 4;
    unsigned different = 0;
    for (UINT row = 0; row < d.Height; row++)
      different += m.RowPitch < pitch || memcmp((uint8_t *)m.pData + (size_t)row * m.RowPitch,
                                                p->packed + row * pitch, pitch) != 0;
    ID3D11DeviceContext_Unmap(p->ctx, (ID3D11Resource *)staging, 0);
    struct AVSHA *sha = av_sha_alloc();
    if (!sha) hr = E_OUTOFMEMORY;
    else {
      uint8_t digest[32];
      av_sha_init(sha, 256);
      av_sha_update(sha, p->packed, pitch * d.Height);
      av_sha_final(sha, digest);
      av_free(sha);
      fprintf(stderr, "[upload-check] sequence %u, different rows %u/%u, CPU %s SHA256=", sequence, different, d.Height, p->ten ? "RGB10A2" : "RGBA");
      for (size_t i = 0; i < sizeof(digest); i++) fprintf(stderr, "%02x", digest[i]);
      fputc('\n', stderr);
      if (different) hr = E_FAIL;
    }
  }
  ID3D11Texture2D_Release(staging);
  return hr;
}
static unsigned timing_path(const Presenter *p) {
  return p->comp ? M7_PATH_TIMED : p->capable ? M7_PATH_GUARDED : p->vrr_requested ? M7_PATH_UNAVAILABLE : M7_PATH_OFF;
}
unsigned ml_dxgi_points(Presenter *p,uint64_t now,M7GraphFrame *out,unsigned n) {
  return p->pace ? p->pace->points(p->policy, now, out, n) : 0;
}
int ml_dxgi_timing(Presenter *p, M7TimingSnapshot *out, size_t size) {
  if (size != sizeof(*out)) return 0;
  *out = m7_snapshot(&p->timing, clock_us(p), timing_path(p), p->fps, p->hz, p->epoch);
  M7DxgiPanel panel = m7_dxgi_read_panel(p->pace,p->policy,out->observed_us,NULL,0,0);
  out->policy = panel.stats;
  out->capture = panel.capture;
  ml_stats_read(out->observed_us,&out->stream);
  return 1;
}
// Keep in sync with diagnostics::Sample (backend-private, not the pacing ABI).
typedef struct {
  uint64_t decoded_us, target_us, submitted_us;
  uint32_t immediate, adaptive_eligible;
  uint64_t receive_us, reassembled_us, decode_submit_us;
  uint32_t epoch, lost_packets;
  uint32_t fixed_mode, period_us;
  uint64_t present_id, prepared_us, planned_refresh_us, display_us, observed_us;
  uint32_t interpolated, repair_rtp, repair_period_us;
} TraceSample;
// Called only with tracing enabled. Newer feedback retires a missing ID
// without assigning its display time to a neighbour. Never wait for the OS.
int ml_dxgi_resolve_trace(Presenter *p, uint64_t id, TraceSample *sample) {
  const M7FixedHistory *h = &p->timing.fixed;
  const M7FixedFrame *f = &h->frames[id % HUD_N];
  if (p->epoch != sample->epoch || f->frame != id || f->present != sample->present_id) return 1;
  if (!f->display && h->matched < id) return 0;
  sample->display_us = f->display;
  sample->observed_us = f->observed;
  return 1;
}
static void record_submission(Presenter *p, uint64_t id, uint64_t present, TraceSample *sample) {
  sample->present_id = present;
  sample->fixed_mode = p->timing.fixed.mode;
  if (!p->comp && !sample->fixed_mode) return; // no per-frame DXGI display estimate
  m7_fixed_submit(&p->timing.fixed,id,present,sample->decoded_us,sample->submitted_us,sample->planned_refresh_us);
}
void ml_dxgi_local_skip(Presenter *p, const M7FrameMeta *frame, uint64_t decoded, TraceSample *sample) {
  ++p->local_replaced;
  *sample = (TraceSample){.decoded_us=decoded,.adaptive_eligible=p->vrr_active,.epoch=p->epoch,
      .fixed_mode=p->timing.fixed.mode,.period_us=p->timing.fixed.period_us,
      .receive_us=frame->receive_us,.reassembled_us=frame->reassembled_us,
      .decode_submit_us=frame->decode_submit_us,.lost_packets=frame->lost_packets};
  ml_stats_render(clock_us(p),decoded,0,0,0,-1);
}
int ml_decoder_can_write_planes(void *handle, int hdr);
int ml_decoder_receive_pyro(void *handle, uint8_t *out, int out_len,
                            M7FrameMeta *meta, const M7PyroPacket *packets,
                            size_t packet_count, uint32_t critical_packets,
                            const M7PyroPlanes *planes);

static int planar_ready(const Presenter *p) {
  if (p->full_range) return 0;
  if (!p->active_hdr) return p->planar10_gpu;
  return (p->native_hdr ? p->hdr10_gpu : p->hdr10_tone_gpu) == 1;
}

// Scheduled VRR draws before the next decode. Fixed ULLM can defer that
// draw, so the caller excludes frames while a previous one owns the planes.
// Write only to discardable inputs. Zero declines without consuming the unit.
int ml_dxgi_receive_pyro(Presenter *p, void *decoder, uint64_t id, M7FrameMeta *meta,
                         const M7PyroPacket *packets, size_t count, uint32_t critical) {
  if (!(p->one_pending || (p->comp && p->vrr_active)) || !p->ten || !planar_ready(p) ||
      !ml_decoder_can_write_planes(decoder, p->active_hdr)) return 0;
  M7PyroPlanes planes = {0};
  unsigned mapped = 0;
  int result = 0;
  for (unsigned i = 0; i < 3; ++i) {
    D3D11_MAPPED_SUBRESOURCE m;
    if (FAILED(ID3D11DeviceContext_Map(p->ctx, (ID3D11Resource *)p->blit.planes[i],
                                        0, D3D11_MAP_WRITE_DISCARD, 0, &m))) goto done;
    ++mapped;
    p->direct_shown = 0;
    unsigned divisor = i && !p->full ? 2 : 1;
    if (m.RowPitch != 2u * p->width / divisor) goto done;
    planes.data[i] = m.pData;
    planes.size[i] = (size_t)m.RowPitch * (p->height / divisor);
  }
  result = ml_decoder_receive_pyro(decoder, NULL, 0, meta, packets, count, critical, &planes);
  if (result > 0) {
    if (!p->direct_frame) fprintf(stderr, "[handoff] PyroWave direct 10-bit plane upload active\n");
    p->direct_frame = id;
  }
done:
  while (mapped) {
    --mapped;
    ID3D11DeviceContext_Unmap(p->ctx, (ID3D11Resource *)p->blit.planes[mapped], 0);
  }
  return result;
}

static uint64_t wait_for_deadline(Presenter *p, uint64_t now, uint64_t duration, uint64_t fine) {
  if (!duration || !p->timer) return 0;
  if (duration > fine) {
    uint64_t sleep_us = duration - fine;
    LARGE_INTEGER due;
    due.QuadPart = -(LONGLONG)(sleep_us * 10);
    if (!SetWaitableTimer(p->timer, &due, 0, NULL, NULL, FALSE)) return 0;
    WaitForSingleObject(p->timer, (DWORD)((sleep_us + 999) / 1000 + 2));
  }
  ++p->waited;
  uint64_t elapsed = clock_us(p) - now;
  // Timer overshoot consumes the fine window. Never spin for the whole
  // hold on an early return or indefinitely on a stalled clock.
  unsigned stagnant = 0;
  while (elapsed < duration && duration - elapsed <= fine && stagnant < 64) {
    YieldProcessor();
    uint64_t next = clock_us(p) - now;
    stagnant = next <= elapsed ? stagnant + 1 : 0;
    elapsed = next;
  }
  return elapsed;
}

// Stack-owned by ml_dxgi_submit. Composition calls back synchronously
// after buffer setup, immediately before the actual Present.
struct M7PresentHandoff {
  Presenter *presenter;
  uint64_t release, fine, waited, begin;
};
uint64_t ml_dxgi_wait_for_present(M7PresentHandoff *h) {
  uint64_t now = clock_us(h->presenter);
  if (now >= h->release) return now;
  h->begin = now;
  h->waited = wait_for_deadline(h->presenter, now, h->release - now, h->fine);
  return clock_us(h->presenter);
}

// yuv is NULL for a picture that only exists in the GPU planes. A generated
// one can repeat it for as long as no later decode has written over them.
static HRESULT draw_video(Presenter *p, const uint8_t *yuv, uint64_t id, int verify_upload,
                          int generated, ID3D11RenderTargetView *target) {
  const int direct = p->direct_frame && (p->direct_frame == id || (generated && !yuv && p->direct_shown));
  if (!yuv && !direct) return E_UNEXPECTED;
  p->direct_shown = direct;
  const int W=p->width,H=p->height;
  int y = W * H * (p->ten ? 2 : 1), uv = p->full ? y : ((W+1)/2)*((H+1)/2)*(p->ten ? 2 : 1),
      w = W * (p->ten ? 2 : 1), cw = p->full ? w : ((W+1)/2)*(p->ten ? 2 : 1);
  const uint8_t *src[] = {yuv, yuv ? yuv + y : NULL, yuv ? yuv + y + uv : NULL, NULL};
  int pitch[] = {w, cw, cw, 0};
  uint8_t *dst[] = {p->packed, NULL, NULL, NULL};
  int dp[] = {W * 4, 0, 0, 0};
  HRESULT draw;
  const int tone_map = p->active_hdr && !p->native_hdr;
  if (direct) {
    BlitColor color = tone_map ? BLIT_BT2020_TO_SDR : p->active_hdr ? BLIT_BT2020_PQ : BLIT_BT709;
    ID3D11PixelShader *shader = blit_planar_shader(&p->blit, color);
    if (!planar_ready(p) || !shader || verify_upload) return E_UNEXPECTED;
    blit_render(&p->blit, p->ctx, target, W, H, p->out_w, p->out_h, 0, shader, tone_map);
    draw = S_OK;
  } else if (planar_ready(p) && !verify_upload) {
    BlitColor color = tone_map ? BLIT_BT2020_TO_SDR : p->active_hdr ? BLIT_BT2020_PQ : BLIT_BT709;
    draw = blit_draw_planar10(&p->blit, p->ctx, target, src, pitch, W, H, p->out_w, p->out_h, p->full, color);
  } else {
    if (sws_scale(p->convert, src, pitch, 0, H, dst, dp) != H)
      return E_FAIL;
    // The byte-exact upload diagnostic compares against CPU-produced pixels.
    const int gpu_tone = tone_map && p->tone_gpu == 1 && !verify_upload;
    if (tone_map && !gpu_tone) {
      uint32_t *px = (uint32_t *)p->packed;
      for (int i = 0; i < W * H; i++) px[i] = tone_pixel(&p->tone, px[i]);
    }
    draw = blit_draw(&p->blit, p->ctx, target, p->packed, W, H, p->out_w, p->out_h, gpu_tone);
  }
  return draw;
}

// Caller-owned for the duration of one plan. This runs on the same D3D
// thread as submit and must not query the pacing policy recursively.
typedef struct {
  Presenter *presenter;
  const uint8_t *yuv;
  uint64_t id;
  int verify, generated, done;
  HRESULT result;
} OriginalDraw;

static void draw_original(void *context) {
  OriginalDraw *d = context;
  d->result = draw_video(d->presenter, d->yuv, d->id, d->verify, d->generated, d->presenter->target);
  d->done = 1;
}

void *ml_dxgi_device(Presenter *p) { return p->dev; }

// Private Rust bridge. Only the plugin's synchronous callback sees the
// borrowed D3D11 resources. The presenter retains scheduling and feedback.
typedef struct {
  void *context;
  M7RepairFn run;
  int32_t result;
} RepairInput;

int ml_dxgi_shared_open(Presenter *p, HANDLE handle, uint8_t gray) {
  return !p->ten && local_open(&p->local, p->dev, handle, p->width, p->height,
                               p->out_w, p->out_h, gray);
}
int ml_dxgi_shared_acquire(Presenter *p) { return local_acquire(&p->local); }
int ml_dxgi_shared_release(Presenter *p) { return local_release(&p->local); }

long ml_dxgi_submit(Presenter *p, const uint8_t *yuv, uint64_t id, int overlay, int verify_upload,
                    const M7FrameMeta *frame, uint64_t decoded,TraceSample *sample, RepairInput *repair,
                    DrawInputs *draws) {
  const uint32_t *meta = frame->tags;
  const int generated = m7_generated(frame);
  // Record measured producer boundaries even when this presentation is skipped.
  // A missing decoder timestamp stays missing; never train on a plan-time substitute.
  *sample = (TraceSample){.decoded_us = decoded, .adaptive_eligible = p->vrr_active,
      .receive_us = frame->receive_us, .reassembled_us = frame->reassembled_us,
      .decode_submit_us = frame->decode_submit_us, .lost_packets = frame->lost_packets};
  if (decoded >= p->next_perf_log) {
    p->next_perf_log = decoded + 5000000;
    M7StreamStats stats;
    ml_stats_read(decoded, &stats);
    if (stats.live && stats.duration_us) {
      double hz = 1e6/stats.duration_us;
      fprintf(stderr, "[video rate] receive %.1f FPS, decode %.1f FPS, submit %.1f FPS, decode %.2f ms, receive-to-decode queue %.2f ms, render %.2f ms, present skips %llu\n",
              stats.received*hz, stats.decoded*hz, stats.rendered*hz,
              stats.decode_samples ? stats.decode_us/(1000.*stats.decode_samples) : 0.,
              stats.decode_samples ? stats.decode_queue_us/(1000.*stats.decode_samples) : 0.,
              stats.rendered ? stats.render_us/(1000.*stats.rendered) : 0.,
              (unsigned long long)stats.pacing_skips);
      if (p->pace && p->comp && p->vrr_active)
        m7_log_repair_score(p->pace, p->policy, decoded, repair != NULL);
    }
  }
  // Decline before planning, so a repeat that is no longer possible leaves no
  // half-finished entry in the pacing history.
  if (generated && !yuv && !(p->direct_frame && p->direct_shown)) return S_FALSE;
  HRESULT sized = size_target(p);
  sample->epoch = p->epoch; // resizing may have reset the presenter
  sample->fixed_mode = p->timing.fixed.mode;
  sample->period_us = p->timing.fixed.period_us;
  if (sized != S_OK) return sized;
  // Waitable DXGI grants queue capacity, not evidence of a blanking interval.
  // Acquire before planning so the wait is not mistaken for submission error.
  if (p->admission) {
    DWORD wake = WaitForSingleObject(p->admission, 50);
    if (wake == WAIT_TIMEOUT) return S_FALSE;
    if (wake != WAIT_OBJECT_0) return E_FAIL;
  }
  uint64_t prep_start = clock_us(p);
  if (p->comp) {
    ml_dxgi_poll(p);
    drop_target(p);
    HRESULT acquired = ml_comp_acquire(p->comp, &p->back, &p->target);
    if (acquired == S_FALSE) { ++p->timing.busy; ml_stats_render(clock_us(p),decoded,prep_start,0,0,-1); }
    if (acquired != S_OK) return acquired; // busy: skip without blocking the decoder
  }
  uint64_t now = clock_us(p);
  if (!decoded)
    decoded = now;
  int latch = 1;
  // Only a paced presentation can supply a previous deadline. The provider
  // may retime this one image before the single normal scheduling call.
  // A generated picture has no source time, so FSR must not see it.
  int repairing = repair && !generated && !verify_upload && p->pace && !p->one_pending &&
                  (p->vrr_active || p->pacing || p->comp);
  const int full_range = !!(meta[2] & 2);
  const int change_colour = !generated && ((int)meta[3] != p->active_hdr || full_range != p->full_range);
  OriginalDraw original = {p, yuv, id, verify_upload, generated, 0, S_OK};
  uint64_t target = now;
  if (p->pace && !repairing) {
#ifdef M7_DXGI_BROKER
    // The planar draw can use a fresh upload or planes already populated
    // by the decoder. Keep CPU conversion and colour changes in order.
    if (p->ten && !change_colour && !verify_upload && !p->local.acquired && planar_ready(p))
      target = m7_pacing_plan_during(p->pace, p->policy, frame, decoded, now, &latch,
                                     draw_original, &original);
    else
#endif
      target = p->pace->plan(p->policy, frame, decoded, now, &latch);
  }
  p->planned += p->pace != NULL;
  p->tagged += !!meta[2];
  // Generated pictures repeat the last real one, colour included. Their empty
  // metadata must not switch an HDR stream to SDR and back.
  if (change_colour) {
    p->full_range = full_range;
    if (!colour(p, !!meta[3])) return E_FAIL;
  }
  if (p->local.acquired) {
    if (generated || yuv || verify_upload) return E_INVALIDARG;
    local_draw(&p->local, &p->blit, p->ctx, p->target, p->out_w, p->out_h);
  } else {
    if (!original.done) draw_original(&original);
    if (FAILED(original.result)) return original.result;
  }
  M7RepairScheduleV1 schedule = {.decoded_us = sample->decoded_us, .refresh_us = (uint32_t)p->period_us};
  uint64_t overlap = m7_repair_overlap_us(p->repair_hold, frame->reassembled_us, frame->decode_submit_us);
  if (!generated) p->repair_hold = (M7RepairHold){0};
  if (repairing) {
    // Borrow the original RGB surface. Direct PyroWave planes have no
    // readable CPU copy. Never wait for a future decode or read pixels back.
    M7DxgiDeadline deadline = {0};
    M7DxgiBatch batch = {
      .input = {
        .base = {
          .size = sizeof(M7DxgiRepairFrameV1), .epoch = p->epoch, .id = id, .frame = frame,
          .context = p->ctx, .back = p->back, .target = p->target,
          .previous_target_us = p->last_repair_target, .now_us = clock_us(p),
          .schedule = p->comp && p->vrr_active ? &schedule : NULL
        },
        .overlap_us = overlap
      },
      .decoded = decoded, .now = now, .refresh = p->period_us, .deadline = &deadline
    };
#ifdef M7_DXGI_BROKER
    // On the CPU conversion path, combining the requests reduced the
    // number of waits but increased overall frame preparation time.
    if (p->ten && planar_ready(p)) m7_pacing_bind_batch(&batch, p->pace, p->policy);
#endif
    repair->result = repair->run(repair->context, &batch.input.base, &sample->repair_rtp);
    if (repair->result == 1) {
      sample->interpolated = 1;
      ID3D11DeviceContext_OMSetRenderTargets(p->ctx, 1, &p->target, NULL);
      ID3D11DeviceContext_PSSetShader(p->ctx, p->blit.ps, NULL, 0);
    }
    target = m7_dxgi_finish_plan(p->pace, p->policy, &batch, repair->result,
                                sample->repair_rtp, &latch, &schedule);
    // Preserve spacing for the first native slot after rate lock ends.
    if (p->repair_paced && p->last_repair_target && target < p->last_repair_target + p->period_us)
      target = p->last_repair_target + p->period_us;
    sample->repair_period_us = schedule.source_period_us;
    p->repair_paced = schedule.source_period_us != 0;
    // A failed submission must not anchor the next correction.
    p->last_repair_target = 0;
  }
  sample->target_us = target;
  if (verify_upload) {
    HRESULT check = check_upload(p, meta[0]);
    if (FAILED(check)) return check;
  }
  if (draws && !verify_upload) {
    const D3D11_VIEWPORT fit = blit_fit(p->width, p->height, p->out_w, p->out_h);
    uint64_t at = clock_us(p);
    M7DrawFrameV1 args = {
      .size = sizeof(args), .epoch = p->epoch, .id = id, .frame = frame,
      .target_us = target > at ? target : 0, .now_us = at,
      .width = p->out_w, .height = p->out_h,
      .colour = p->native_hdr ? M7_COLOUR_PQ_BT2020 : M7_COLOUR_SRGB,
      .picture = {{0, 0, 1, 1}, {fit.TopLeftX / p->out_w, fit.TopLeftY / p->out_h, fit.Width / p->out_w, fit.Height / p->out_h}},
      .context = p->ctx, .target = p->target
    };
    if (draw_stage_run(&p->draws, p->dev, p->ctx, p->back, p->target, &args, draws))
      blit_bind(&p->blit, p->ctx, p->target);
  }
  hud_draw(&p->hud, &p->timing, p->dev, p->ctx, p->out_w, p->out_h, overlay, p->native_hdr,
           timing_path(p), p->fps, p->hz, p->epoch, clock_us(p), p->layout);
  if (p->local.acquired) {
    HRESULT finish = local_finish(&p->local, &p->blit, p->dev, p->ctx, p->back);
    if (FAILED(finish)) return finish;
  }
  if (p->comp) {
    ID3D11DeviceContext_OMSetRenderTargets(p->ctx, 0, NULL, NULL);
    ID3D11DeviceContext_Flush(p->ctx);
    uint64_t enqueue = clock_us(p);
    sample->prepared_us = enqueue;
    p->pace->prepared(p->policy, prep_start, enqueue);
    timing_record(&p->timing.prep, enqueue, enqueue - prep_start);
    if (p->one_pending) {
      if (!p->qualifying && p->handoff.pending) return E_UNEXPECTED; // last line of defense at Present
      const uint64_t period = p->period_us;
      sample->planned_refresh_us = p->qualifying ? 0 : m7_handoff_refresh(p->handoff.flip,period,enqueue);
      target = m7_handoff_eligibility(sample->planned_refresh_us,period);
      sample->target_us = target;
    } else if (!target) target = enqueue;
    if (target > enqueue && target - enqueue > M7_VRR_QUEUE_HORIZON_US) {
      // Do not queue an image at a stale/discontinuous future deadline.
      ml_dxgi_reset(p);
      return S_FALSE;
    }
    M7PresentHandoff handoff = {.presenter=p};
    if (p->vrr_active && p->fps > 0) {
      uint64_t queued = frame->reassembled_us && frame->decode_submit_us >= frame->reassembled_us ?
          frame->decode_submit_us - frame->reassembled_us : 0;
      if (!generated) m7_vrr_observe_source(&p->timing.source, meta);
      uint64_t ready = clock_us(p);
      uint64_t period = 1000000u / p->fps;
      int active = repairing && repair->result >= 0;
      uint64_t received = frame->receive_us && frame->receive_us <= frame->reassembled_us ?
                          frame->receive_us : frame->reassembled_us;
      uint64_t wait = active ? m7_vrr_repair_wait_us(&p->timing, target, ready, period,
          schedule.source_period_us, queued, received, overlap) :
          m7_vrr_wait_us(&p->timing, target, ready, period, queued);
      handoff.release = ready + wait;
      handoff.fine = m7_vrr_slot_fine_wait_us(&p->timing, target, wait, active);
    }
    uint64_t os_id = 0;
    HRESULT hr = ml_comp_present(p->comp, target, &os_id, &handoff, &enqueue);
    sample->submitted_us = enqueue;
    // The provider uses nonzero scheduled time to identify Composition;
    // ASAP has no future deadline. Keep the actual SetTargetTime(0) in the trace.
    uint64_t effective = target ? target : enqueue;
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(id, enqueue, clock_us(p), 3, 0, 0);
#endif
    if (p->pace) p->pace->commit(p->policy, id, enqueue, hr == S_OK, 0, effective);
    if (hr == S_OK) {
      timing_interval(&p->timing.cpu, &p->timing.last_submit, enqueue);
      if (repairing && (!sample->interpolated || schedule.source_period_us)) {
        if (schedule.source_period_us && handoff.waited) {
          uint64_t end = handoff.begin + handoff.waited;
          p->repair_hold = (M7RepairHold){handoff.begin, end < handoff.release ? end : handoff.release};
        }
        // A late handoff is the actual pacing anchor. Do not compound the
        // miss by compressing the next interval against an obsolete target.
        p->last_repair_target = p->vrr_active && enqueue > target ? enqueue : target;
      }
      p->slots[os_id % 64] = (struct slot){os_id, id, target};
      record_submission(p,id,os_id,sample);
      if (p->one_pending) {
        p->handoff.pending = os_id; p->handoff.submitted = enqueue;
        p->capped_submits += !p->qualifying;
      }
    }
    // Attribute the deliberate hold to queue time, not render work.
    ml_stats_render(clock_us(p),decoded,prep_start+handoff.waited,enqueue,hr == S_OK,
                    repairing ? (int)sample->interpolated : -1);
    return hr;
  }
  if (p->upload_done && p->capable && p->vsync && !latch) {
    ID3D11DeviceContext_End(p->ctx, (ID3D11Asynchronous *)p->upload_done);
    ID3D11DeviceContext_Flush(p->ctx);
  }
  now = clock_us(p);
  sample->prepared_us = now;
  if (p->pace && (p->capable || p->pacing)) p->pace->prepared(p->policy,prep_start,now);
  timing_record(&p->timing.prep, now, now - prep_start);
  if (!(p->capable || p->pacing))target=now;
  if (target > now && target - now <= 40000) {
    wait_for_deadline(p, now, target-now, 0);
  } else if (target > now) {
#ifdef M7_SESSION_HOOKS
    extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
    m7_presentation(0, clock_us(p), 0, 4, 0, 0);
#endif
    if (p->pace) p->pace->reset(p->policy);
    latch = 1;
  }
  int immediate = !p->vsync && (p->swap_flags & DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING);
  if (p->capable && p->vsync && !latch) {
    // A blank observed while the upload is queued may be over before the
    // buffer can flip. Fall back to V-Sync instead of waiting past the target.
    HRESULT ready = ID3D11DeviceContext_GetData(
        p->ctx, (ID3D11Asynchronous *)p->upload_done, NULL, 0,
        D3D11_ASYNC_GETDATA_DONOTFLUSH);
    if (ready == S_OK)
      immediate = blank_now(p);
    else if (++p->upload_fallbacks == 1)
      fprintf(stderr, "[pacing] synchronized flip: GPU upload readiness unconfirmed (0x%08lx)\n",
              (unsigned long)ready);
  }
  uint64_t enqueue = clock_us(p);
  sample->submitted_us=enqueue;sample->immediate=immediate;
  HRESULT hr = IDXGISwapChain1_Present(
      p->swap, (immediate || !p->vsync) ? 0 : 1, immediate ? DXGI_PRESENT_ALLOW_TEARING : 0);
#ifdef M7_SESSION_HOOKS
  extern void m7_presentation(uint64_t, uint64_t, uint64_t, unsigned, unsigned, unsigned);
  m7_presentation(id, enqueue, clock_us(p), 3, 0, 0);
#endif
  if (p->pace) p->pace->commit(p->policy, id, enqueue, hr == S_OK, !immediate, 0);
  if (hr == S_OK && repairing && !sample->interpolated) p->last_repair_target = target;
  if (hr == S_OK && immediate && p->capable)
    p->adaptive++;
  if (hr == S_OK) {
    timing_interval(&p->timing.cpu, &p->timing.last_submit, enqueue);
    UINT n;
    if (SUCCEEDED(IDXGISwapChain1_GetLastPresentCount(p->swap, &n))) {
      p->prior = n;
      p->slots[n % 64] = (struct slot){n, id, 0};
    } else n = 0;
    record_submission(p,id,n,sample);
    ml_dxgi_poll(p);
  }
  ml_stats_render(clock_us(p),decoded,prep_start,enqueue,hr == S_OK,
                  repairing ? (int)sample->interpolated : -1);
  return hr;
}

uint64_t ml_dxgi_clock(Presenter *p) { return clock_us(p); }

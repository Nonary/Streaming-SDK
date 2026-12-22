#include <wchar.h>
#include "presentation_timing.h"

// Rasterize text at most four times a second. Draw the cached texture into
// the SAME render target as video, never an overlay HWND or a second Present.
#define HUD_W 1180
// The graph can also be toggled on top of a full five-entry layout:
// stream (13 rows), detailed (9), compact (4) and both latency rows (3).
#define HUD_H (582 + 29 * 23 + 5)
typedef struct {
  HDC dc;
  HBITMAP bitmap, old_bitmap;
  HFONT font, symbol_font, old_font;
  HANDLE font_resource;
  ID3D11BlendState *blend;
  void *source;
  void (*read)(void *,uint64_t,M7StreamStats *,M7CaptureStats *,M7CompactText *,char *,size_t);
  const void *(*capture)(void *,uint64_t);
  int (*graph)(const void *,const M7GraphCanvas *);
  // One outstanding observation. Only the presenter touches the device and
  // live controller; the raster thread consumes an immutable snapshot.
  HANDLE work, thread;
  volatile LONG state, stopping; // 0 idle, 1 rendering, 2 DIB ready
  struct {
    M7TimingSnapshot sample; M7CompactText compact; char summary[800]; const void *picture;
    int flags, hdr, height, width, classic, source_hdr; uint8_t layout[6];
  } job;
  int texture_flags,texture_hdr;
  const char *codec;
  int stream_w, stream_h, ten_bit, full_chroma, source_hdr;
  const void *font_data; unsigned font_len;
  void *bits;
  ID3D11RasterizerState *clip;
  ID3D11Texture2D *texture;
  ID3D11ShaderResourceView *srv;
  uint64_t updated;
  int flags, hdr, height, width, classic, disabled;
} TimingHud;
static void hud_close(TimingHud *h) {
  if (h->thread) {
    InterlockedExchange(&h->stopping,1); SetEvent(h->work);
    WaitForSingleObject(h->thread,INFINITE); CloseHandle(h->thread);
  }
  if (h->work) CloseHandle(h->work);
  if (h->blend) ID3D11BlendState_Release(h->blend);
  if (h->clip) ID3D11RasterizerState_Release(h->clip);
  if (h->srv) ID3D11ShaderResourceView_Release(h->srv);
  if (h->texture) ID3D11Texture2D_Release(h->texture);
  if (h->old_font) SelectObject(h->dc, h->old_font);
  if (h->old_bitmap) SelectObject(h->dc, h->old_bitmap);
  if (h->symbol_font) DeleteObject(h->symbol_font);
  if (h->font) DeleteObject(h->font);
  if (h->bitmap) DeleteObject(h->bitmap);
  if (h->dc) DeleteDC(h->dc);
  if (h->font_resource) RemoveFontMemResourceEx(h->font_resource);
}
static DWORD WINAPI hud_worker(void *ctx);
static int hud_open(TimingHud *h, ID3D11Device *dev) {
  BITMAPINFO bi = {0};
  bi.bmiHeader = (BITMAPINFOHEADER){.biSize=sizeof(BITMAPINFOHEADER), .biWidth=HUD_W, .biHeight=-HUD_H, .biPlanes=1, .biBitCount=32, .biCompression=BI_RGB};
  if (!(h->dc = CreateCompatibleDC(NULL))) return 0;
  h->bitmap = CreateDIBSection(h->dc, &bi, DIB_RGB_COLORS, &h->bits, NULL, 0);
  DWORD fonts=0;
  if (h->font_data) h->font_resource=AddFontMemResourceEx((void *)h->font_data,h->font_len,NULL,&fonts);
  h->font = CreateFontW(-20, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
      OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, DEFAULT_PITCH, h->font_resource ? L"ModeSeven" : L"Consolas");
  if (!h->bitmap || !h->font) return 0;
  h->old_bitmap = SelectObject(h->dc, h->bitmap); h->old_font = SelectObject(h->dc, h->font);
  // ModeSeven lacks U+00B1; GDI TextOutW does not guarantee font fallback.
  h->symbol_font = CreateFontW(-20, 0, 0, 0, FW_NORMAL, FALSE, FALSE, FALSE, DEFAULT_CHARSET,
      OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, FIXED_PITCH, L"Consolas");
  SetBkMode(h->dc, TRANSPARENT);
  D3D11_TEXTURE2D_DESC td = {0};
  td.Width = HUD_W; td.Height = HUD_H; td.MipLevels = td.ArraySize = td.SampleDesc.Count = 1;
  td.Format = DXGI_FORMAT_B8G8R8A8_UNORM; td.BindFlags = D3D11_BIND_SHADER_RESOURCE;
  D3D11_RASTERIZER_DESC rd = {0}; rd.FillMode = D3D11_FILL_SOLID; rd.CullMode = D3D11_CULL_NONE;
  rd.ScissorEnable = rd.DepthClipEnable = TRUE;
  D3D11_BLEND_DESC bd = {0};
  bd.RenderTarget[0] = (D3D11_RENDER_TARGET_BLEND_DESC){TRUE,D3D11_BLEND_ONE,D3D11_BLEND_INV_SRC_ALPHA,D3D11_BLEND_OP_ADD,D3D11_BLEND_ONE,D3D11_BLEND_INV_SRC_ALPHA,D3D11_BLEND_OP_ADD,D3D11_COLOR_WRITE_ENABLE_ALL};
  return SUCCEEDED(ID3D11Device_CreateBlendState(dev,&bd,&h->blend)) && SUCCEEDED(ID3D11Device_CreateRasterizerState(dev,&rd,&h->clip)) &&
      SUCCEEDED(ID3D11Device_CreateTexture2D(dev, &td, NULL, &h->texture)) &&
      SUCCEEDED(ID3D11Device_CreateShaderResourceView(dev, (ID3D11Resource *)h->texture, NULL, &h->srv)) &&
      (h->work=CreateEventW(NULL,FALSE,FALSE,NULL)) &&
      (h->thread=CreateThread(NULL,0,hud_worker,h,0,NULL));
}
static void hud_line(TimingHud *h, int *y, COLORREF c, const char *s) {
  // Almost-black shadow distinguishes it from the transparent DIB key.
  WCHAR wide[1024];
  int count=MultiByteToWideChar(CP_UTF8,0,s,-1,wide,1024);
  if (!count) return;
  HFONT previous = NULL;
  if (h->symbol_font && wcschr(wide, L'\x00b1')) previous = SelectObject(h->dc,h->symbol_font);
  int n=count-1; SIZE extent;
  if (GetTextExtentPoint32W(h->dc,wide,n,&extent) && extent.cx+6>h->job.width) h->job.width=extent.cx+6;
  SetTextColor(h->dc,RGB(1,1,1));
  for (int dx=-1;dx<=1;dx++) for (int dy=-1;dy<=1;dy++)
    if (dx || dy) TextOutW(h->dc,1+dx,*y+dy,wide,n);
  TextOutW(h->dc,3,*y+2,wide,n);
  SetTextColor(h->dc,c); TextOutW(h->dc,1,*y,wide,n); *y+=23;
  if (previous) SelectObject(h->dc,previous);
}
static void hud_numbers(char *buf, size_t size, const char *label, M7TimingMetric m) {
  if (m.samples) snprintf(buf, size, "%s    %.2f / %.2f ms", label, m.median_us / 1000., m.p95_us / 1000.);
  else snprintf(buf, size, "%s    collecting...", label);
}
static void graph_label(void *ctx,const char *s,int x,int y,uint32_t color) {
  TimingHud *h=ctx; SetTextColor(h->dc,color); TextOutA(h->dc,x,y,s,(int)strlen(s));
}
static void graph_line(void *ctx,int x,int y,int xx,int yy,uint32_t color,int stroke) {
  TimingHud *h=ctx; SetDCPenColor(h->dc,color);
  for (int i=0;i<stroke;i++) { MoveToEx(h->dc,x,y+i,NULL); LineTo(h->dc,xx,yy+i); }
}
#include "stream_text.h"
static void stream_text(TimingHud *h,int *y,COLORREF ink,const M7StreamStats *s,unsigned fps) {
  char codec[64];
  snprintf(codec,sizeof codec,"%s%s%s",h->codec,h->ten_bit ? (h->job.source_hdr ? " 10-bit HDR" : " 10-bit SDR") : "",h->full_chroma ? " 4:4:4" : "");
  M7StreamLines lines;
  m7_stream_layout(&lines,s,h->stream_w,h->stream_h,fps,codec,0);
  for (unsigned i=0;i<lines.count;i++) hud_line(h,y,ink,lines.text[i]);
}
static void hud_raster(TimingHud *h) {
    const M7TimingSnapshot sample=h->job.sample;
    const unsigned path=sample.path,fps=sample.fps,hz=sample.hz;
    const int flags=h->job.flags,hdr=h->job.hdr;
    const uint8_t *layout=h->job.layout;
    const char *mode = sample.handoff ? "ULLM: fixed refresh" :
        sample.fixed.mode == M7_SYNC_CONTROL ? "Fixed Composition control" :
        path == M7_PATH_TIMED ? "VRR: timed" : path == M7_PATH_GUARDED ? "VRR: guarded" : path == M7_PATH_OFF ? "VRR: off" : "VRR: unavailable";
    int comp = path == M7_PATH_TIMED;
    int classic = !(flags&2);
    for (int i=1;i<=5;i++) if (layout[i]==6 || layout[i]==7 || layout[i]>=10) classic=1;
    const COLORREF ink = classic ? (hdr ? RGB(120,144,1) : RGB(212,255,0)) : (hdr ? RGB(145,145,145) : RGB(250,251,255));
    const COLORREF accent = hdr ? RGB(118,144,145) : RGB(104,226,238);
    RECT all = {0,0,HUD_W,HUD_H}; HBRUSH brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(h->dc,classic ? RGB(0,0,0) : RGB(15,19,27)); FillRect(h->dc,&all,brush);
    char buf[256]; char *summary=h->job.summary;
    h->job.width=1; h->job.classic=classic;
    int y=1, graph_height=0, showgraph=!!(flags&1);
    if (flags&2) for (int i=1;i<=5;i++) if (layout[i]==8) showgraph=1;
    if (showgraph && h->job.picture && h->graph) {
      SelectObject(h->dc,GetStockObject(DC_PEN));
      RECT panel={0,0,800,582}; SetDCBrushColor(h->dc,RGB(8,12,18)); FillRect(h->dc,&panel,brush);
      M7GraphCanvas canvas={h,graph_label,graph_line};
      int gh=h->graph(h->job.picture,&canvas);
      graph_height=gh;
      if (gh) {y+=gh; h->job.width=800;}
      panel.top=gh; SetDCBrushColor(h->dc,classic ? RGB(0,0,0) : RGB(15,19,27)); FillRect(h->dc,&panel,brush);
    }
    if (flags & 2) {
      int fresh = sample.error.samples != 0;
      if (!classic) {
        snprintf(buf,sizeof buf,"%s   |   %u fps stream   /   %u Hz mode",mode,fps,hz);
        hud_line(h,&y,accent,buf);
        hud_line(h,&y,ink,fresh ? "Independent flips observed   |   median / p95" :
                 (comp ? "No recent flips   |   median / p95" : "DXGI: no flip timestamps   |   median / p95"));
      }
      for (unsigned i=1;i<=5 && layout[i];++i) {
        switch (layout[i]) {
          case 1: if (!fresh) continue; hud_numbers(buf,sizeof buf,"Flip interval",sample.flip); break;
          case 2: if (!fresh) continue; hud_numbers(buf,sizeof buf,sample.handoff ? "Flip minus eligibility" : "Flip minus target",sample.error); break;
          case 3: hud_numbers(buf,sizeof buf,"CPU submit interval",sample.submit); break;
          case 4: hud_numbers(buf,sizeof buf,"CPU render prep",sample.prep); break;
          case 5: if (!comp) continue; snprintf(buf,sizeof buf,"No free buffer: %u frames skipped",sample.busy); break;
          case 6: stream_text(h,&y,ink,&sample.stream,fps); continue;
          case 9: case 11: {
            // The compact fixed-sync number must include presentation in both
            // modes. Keep the submit-only fallback in the detailed layout.
            const char *latency = h->job.compact.latency;
            if (layout[i]==11 && sample.fixed.mode && !m7_fixed_latency_ready(&sample))
              latency = "Capture-to-Display: waiting for matched feedback";
            hud_line(h,&y,ink,latency);
            if (layout[i]==9 && sample.capture.eligible) {
              const char *source = "";
              switch (sample.capture.endpoint) {
                case M7_CAPTURE_DISPLAY: source=" | OS flip"; break;
                case M7_CAPTURE_BOUNDED_REFRESH: case M7_CAPTURE_PRESENT_WINDOW:
                case M7_CAPTURE_REFRESH_ESTIMATE: source=" | DXGI estimate; \xC2\xB1 for median"; break;
                case M7_CAPTURE_MODELED_RENDER: source=" | Modeled capture; OS flip"; break;
                case M7_CAPTURE_MODELED_SUBMIT: case M7_CAPTURE_MODELED_PRESENT: source=" | Modeled"; break;
              }
              snprintf(buf,sizeof buf,"  Matched frames: %llu/%llu%s",
                (unsigned long long)sample.capture.displayed,(unsigned long long)sample.capture.eligible,source);
              hud_line(h,&y,ink,buf);
            }
            continue;
          }
          case 7: case 10: {
            char *line=layout[i]==7 ? summary : h->job.compact.policy;
            while (*line) { char *end=strchr(line,'\n'); if (end) *end=0;
              hud_line(h,&y,ink,line); if (!end) break; line=end+1; }
            continue;
          }
          default: continue;
        }
        hud_line(h,&y,ink,buf);
      }
    }
    h->job.height = y+4 < HUD_H ? y+4 : HUD_H;
    GdiFlush();
    uint32_t *pixels=h->bits;
    for(int i=0;i<h->job.height*HUD_W;i++) {
      const uint32_t rgb=pixels[i]&0xffffff;
      if (i/HUD_W<graph_height && i%HUD_W<800 && rgb==0x080c12) pixels[i]=0xeb070b11; // premultiplied Qt graph background
      else pixels[i]=rgb ? rgb|0xff000000 : 0;
    }
}
static DWORD WINAPI hud_worker(void *ctx) {
  TimingHud *h=ctx;
  while (WaitForSingleObject(h->work,INFINITE)==WAIT_OBJECT_0) {
    if (InterlockedCompareExchange(&h->stopping,0,0)) break;
    hud_raster(h); InterlockedExchange(&h->state,2);
  }
  return 0;
}
static void hud_draw(TimingHud *h, const PresentationTiming *t, ID3D11Device *dev, ID3D11DeviceContext *ctx,
                     UINT w, UINT height, int flags, int hdr, unsigned path, unsigned fps, unsigned hz, unsigned epoch, uint64_t now, const uint8_t layout[6]) {
  if (!flags || h->disabled) { h->flags=0; return; }
  if (!h->thread && !hud_open(h,dev)) {
    h->disabled=1; fprintf(stderr,"[stats] GPU timing panel unavailable; continuing playback\n"); return;
  }
  LONG state=InterlockedCompareExchange(&h->state,0,0);
  if (state==2) {
    if (h->job.flags==flags && h->job.hdr==hdr && h->job.sample.epoch==epoch) {
      h->width=h->job.width; h->classic=h->job.classic; h->height=h->job.height; h->texture_flags=flags; h->texture_hdr=hdr;
      D3D11_BOX box={0,0,0,HUD_W,(UINT)h->height,1};
      ID3D11DeviceContext_UpdateSubresource(ctx,(ID3D11Resource *)h->texture,0,&box,h->bits,HUD_W*4,0);
    }
    InterlockedExchange(&h->state,0); state=0;
  }
  if (!state && (flags!=h->flags || hdr!=h->hdr || h->job.sample.epoch!=epoch || now-h->updated>=250000)) {
    int graph=!!(flags&1);
    if (flags&2) for (int i=1;i<=5;i++) if(layout[i]==8) graph=1;
    h->job.sample=m7_snapshot(t,now,path,fps,hz,epoch);
    h->job.summary[0]=0; h->job.compact=(M7CompactText){0};
    if ((flags&2) && h->read) h->read(h->source,now,&h->job.sample.stream,&h->job.sample.capture,&h->job.compact,h->job.summary,sizeof h->job.summary);
    h->job.picture=graph && h->capture ? h->capture(h->source,now) : NULL;
    memcpy(h->job.layout,layout,6); h->job.flags=flags; h->job.hdr=hdr; h->job.source_hdr=h->source_hdr;
    h->updated=now; h->flags=flags; h->hdr=hdr;
    InterlockedExchange(&h->state,1); SetEvent(h->work);
  }
  // A timing reset invalidates pending measurements, not the displayed image.
  // Keep drawing it until the first current-epoch raster is ready to upload.
  if (!h->height || h->texture_flags!=flags || h->texture_hdr!=hdr) return;
  // Crop unused panel rows; restore the default video rasterizer after drawing.
  float scale = (w>=3840 && height>=2160 ? 1.3f : 1.f) * (layout[0]/100.f);
  int margin=h->classic ? 0 : 14;
  int content=h->classic && h->width<HUD_W ? h->width : HUD_W;
  if (scale*(h->height+margin)>height) scale=(float)height/(h->height+margin);
  if (scale*(content+margin)>w) scale=(float)w/(content+margin);
  D3D11_VIEWPORT vp = {margin*scale, margin*scale, HUD_W*scale, HUD_H*scale, 0, 1};
  D3D11_RECT rect = {0,0,(LONG)w,(LONG)((margin+h->height)*scale)};
  ID3D11DeviceContext_RSSetState(ctx,h->clip);
  ID3D11DeviceContext_RSSetScissorRects(ctx,1,&rect);
  ID3D11DeviceContext_RSSetViewports(ctx,1,&vp);
  ID3D11DeviceContext_PSSetShaderResources(ctx,0,1,&h->srv);
  ID3D11DeviceContext_OMSetBlendState(ctx,h->blend,NULL,0xffffffff);
  ID3D11DeviceContext_Draw(ctx,3,0);
  ID3D11DeviceContext_OMSetBlendState(ctx,NULL,NULL,0xffffffff);
  ID3D11DeviceContext_RSSetState(ctx,NULL);
  ID3D11ShaderResourceView *none = NULL; ID3D11DeviceContext_PSSetShaderResources(ctx,0,1,&none);
}

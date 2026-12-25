// Run on Windows with D3D11 WARP; no window or HDR display required.
#define COBJMACROS
#include <d3d11.h>
#include <stdio.h>
#include <stdlib.h>
#include "../dxgi_blit.h"
#define OK(op) do { HRESULT hr_=(op); if (FAILED(hr_)) { \
  fprintf(stderr,"line %d HRESULT %08lx\n",__LINE__,(unsigned long)hr_); return 1; } } while (0)
#define RGB10(r,g,b) (0xc0000000u | (r) | ((g)<<10) | ((b)<<20))

int main(void) {
  ID3D11Device *dev;
  ID3D11DeviceContext *ctx;
  OK(D3D11CreateDevice(NULL,D3D_DRIVER_TYPE_WARP,NULL,0,NULL,0,D3D11_SDK_VERSION,&dev,NULL,&ctx));
  VideoBlit blit={0}; ToneMap tone;
  tone_init(&tone);
  OK(blit_open(&blit,dev,4,4,DXGI_FORMAT_R10G10B10A2_UNORM));
  OK(blit_open_tone(&blit,dev,&tone));
  D3D11_TEXTURE2D_DESC d={0}; d.Width=d.Height=4;
  d.ArraySize=d.MipLevels=d.SampleDesc.Count=1;
  d.Format=DXGI_FORMAT_R10G10B10A2_UNORM; d.BindFlags=D3D11_BIND_RENDER_TARGET;
  ID3D11Texture2D *target,*readback; ID3D11RenderTargetView *rt;
  OK(ID3D11Device_CreateTexture2D(dev,&d,NULL,&target));
  OK(ID3D11Device_CreateRenderTargetView(dev,(ID3D11Resource*)target,NULL,&rt));
  d.Usage=D3D11_USAGE_STAGING; d.BindFlags=0; d.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
  OK(ID3D11Device_CreateTexture2D(dev,&d,NULL,&readback));
  const uint32_t pixels[]={RGB10(0,0,0), RGB10(1023,1023,1023), RGB10(512,512,512), RGB10(64,64,64),
    RGB10(1023,0,0), RGB10(0,1023,0), RGB10(0,0,1023), RGB10(601,511,855),
    RGB10(23,400,601), RGB10(400,601,23), RGB10(601,23,400), RGB10(855,601,511),
    RGB10(400,400,400), RGB10(620,620,620), RGB10(800,800,800), RGB10(900,900,900)};
  // Turn on the GPU pass, then bypass it with the same resources still alive.
  for (int use_tone=1; use_tone>=0; --use_tone) {
    OK(blit_draw(&blit,ctx,rt,(const uint8_t*)pixels,4,4,4,4,use_tone));
    ID3D11DeviceContext_CopyResource(ctx,(ID3D11Resource*)readback,(ID3D11Resource*)target);
    D3D11_MAPPED_SUBRESOURCE m; OK(ID3D11DeviceContext_Map(ctx,(ID3D11Resource*)readback,0,D3D11_MAP_READ,0,&m));
    for (int y=0; y<4; ++y) for (int x=0; x<4; ++x) {
      uint32_t actual=((uint32_t*)((uint8_t*)m.pData+y*m.RowPitch))[x];
      uint32_t input=pixels[y*4+x], expected=use_tone ? tone_pixel(&tone,input) : input;
      int match=(actual>>30)==3;
      for (int shift=0; shift<30; shift+=10)
        if (abs((int)((actual>>shift)&1023)-(int)((expected>>shift)&1023))>use_tone) match=0;
      if (!match) {
        fprintf(stderr,"tone %d pixel %d,%d actual %08x expected %08x\n",use_tone,x,y,actual,expected);
        return 2;
      }
    }
    ID3D11DeviceContext_Unmap(ctx,(ID3D11Resource*)readback,0);
  }
  // Check limited-range black/white and a chromatic BT.2020/BT.709 sample.
  // Exercise both plane layouts and switch HDR modes without recreating video.
  for (int full=0; full<=1; ++full) {
    VideoBlit planar={0};
    OK(blit_open(&planar,dev,4,4,DXGI_FORMAT_R10G10B10A2_UNORM));
    OK(blit_open_planar10(&planar,dev,4,4,full));
    OK(blit_open_tone(&planar,dev,&tone));
    OK(blit_open_hdr10(&planar,dev,0));
    OK(blit_open_hdr10(&planar,dev,1));
    uint16_t y[16], u[16], v[16];
    for (int i=0;i<16;++i) { y[i]=i&1 ? 940 : 64; u[i]=v[i]=512; }
    const uint8_t *src[]={(uint8_t*)y,(uint8_t*)u,(uint8_t*)v};
    const int pitch[]={8,full?8:4,full?8:4};
    for (int colored=0; colored<=1; ++colored) {
      if (colored) for (int i=0;i<16;++i) { y[i]=502; u[i]=288; v[i]=736; }
      const BlitColor modes[]={BLIT_BT2020_TO_SDR,BLIT_BT2020_PQ,BLIT_BT709};
      for (int i=0;i<3;++i) {
        BlitColor mode=modes[i];
        OK(blit_draw_planar10(&planar,ctx,rt,src,pitch,4,4,4,4,full,mode));
        ID3D11DeviceContext_CopyResource(ctx,(ID3D11Resource*)readback,(ID3D11Resource*)target);
        D3D11_MAPPED_SUBRESOURCE m;
        OK(ID3D11DeviceContext_Map(ctx,(ID3D11Resource*)readback,0,D3D11_MAP_READ,0,&m));
        for (int row=0;row<4;++row) for (int x=0;x<4;++x) {
          uint32_t got=((uint32_t*)((uint8_t*)m.pData+row*m.RowPitch))[x];
          uint32_t want=x&1 ? 0xffffffffu : 0xc0000000u;
          if (colored) want=mode==BLIT_BT709 ? RGB10(914u,440u,37u) : RGB10(889u,407u,30u);
          if (mode==BLIT_BT2020_TO_SDR) want=tone_pixel(&tone,want);
          for (int shift=0;shift<30;shift+=10) {
            if (abs((int)((got>>shift)&1023)-(int)((want>>shift)&1023))>1 || (got>>30)!=3) {
              fprintf(stderr,"planar10 full=%d mode=%d sample=%d pixel %d,%d got %08x want %08x\n",full,mode,colored,x,row,got,want);
              return 3;
            }
          }
        }
        ID3D11DeviceContext_Unmap(ctx,(ID3D11Resource*)readback,0);
      }
    }
    blit_close(&planar);
  }
  ID3D11DeviceContext_ClearState(ctx); blit_close(&blit);
  ID3D11RenderTargetView_Release(rt); ID3D11Texture2D_Release(target); ID3D11Texture2D_Release(readback);
  ID3D11DeviceContext_Release(ctx); ID3D11Device_Release(dev);
  puts("Packed and planar tone mapping match reference; SDR and native HDR verified for both chroma layouts");
  return 0;
}

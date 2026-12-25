// Offscreen Windows regression. Does not create a window, present or change a display.
#define COBJMACROS
#include <d3d11.h>
#include <stdint.h>
#include <stdio.h>
#include <assert.h>
#include "../dxgi_blit.h"
#include "../timing_hud.h"
#define OK(op) do { HRESULT hr_=(op); if(FAILED(hr_)) {fprintf(stderr,"line %d HRESULT %08lx\n",__LINE__,(unsigned long)hr_);return 1;} } while(0)
static int wait_for_raster(TimingHud *hud) {
  for (int i=0;i<1000;i++) {
    if (InterlockedCompareExchange(&hud->state,0,0)==2) return 1;
    Sleep(2);
  }
  fprintf(stderr,"Timed out waiting for HUD raster\n");
  return 0;
}
int main(void) {
  ID3D11Device *dev; ID3D11DeviceContext *ctx;
  OK(D3D11CreateDevice(NULL,D3D_DRIVER_TYPE_WARP,NULL,0,NULL,0,D3D11_SDK_VERSION,&dev,NULL,&ctx));
  VideoBlit blit={0}; TimingHud hud={0}; PresentationTiming timing={0};
  timing.last_flip=990000; timing_record(&timing.flip,990000,16667); timing_record(&timing.error,990000,-125);
  const uint8_t tv[6]={130,1,2,3,0,0};
  const uint8_t classic[6]={130,6,10,11,0,0}; hud.codec="fixture";
  uint32_t video[16]; for(unsigned i=0;i<16;i++) video[i]=0xff442211;
  OK(blit_open(&blit,dev,4,4,DXGI_FORMAT_R8G8B8A8_UNORM));
  D3D11_TEXTURE2D_DESC d={0}; d.Width=3840;d.Height=2160;d.ArraySize=d.MipLevels=d.SampleDesc.Count=1;
  d.Format=DXGI_FORMAT_R8G8B8A8_UNORM;d.BindFlags=D3D11_BIND_RENDER_TARGET;
  ID3D11Texture2D *target,*readback; ID3D11RenderTargetView *rt;
  OK(ID3D11Device_CreateTexture2D(dev,&d,NULL,&target));
  OK(ID3D11Device_CreateRenderTargetView(dev,(ID3D11Resource*)target,NULL,&rt));
  d.Usage=D3D11_USAGE_STAGING;d.BindFlags=0;d.CPUAccessFlags=D3D11_CPU_ACCESS_READ;
  OK(ID3D11Device_CreateTexture2D(dev,&d,NULL,&readback));
  const char *stages[]={"plugin","reset pending","replacement","hidden"};
  for (int i=0;i<4;i++) {
    OK(blit_draw(&blit,ctx,rt,(uint8_t*)video,4,4,d.Width,d.Height,0));
    if (i==0) {
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,2,0,M7_PATH_TIMED,60,120,1,1000000,tv);
      if (hud.disabled || !wait_for_raster(&hud)) return 2;
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,2,0,M7_PATH_TIMED,60,120,1,1000001,tv);
    } else if (i==1) {
      timing.fixed.mode=M7_SYNC_ULLM;
      timing.fixed.period_us=8333;
      m7_fixed_submit(&timing.fixed,1,5,1230000,1235000,1240000);
      m7_fixed_match(&timing.fixed,1,5,1240000,1241000);
      // Queue a visually distinct old-epoch raster, then reset with it ready
      // but not yet uploaded. The next frame must still show the original HUD.
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,2,0,M7_PATH_TIMED,60,120,1,1250000,classic);
      if (!wait_for_raster(&hud)) return 2;
      OK(blit_draw(&blit,ctx,rt,(uint8_t*)video,4,4,d.Width,d.Height,0));
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,2,0,M7_PATH_TIMED,60,120,2,1250001,classic);
    } else if (i==2) {
      if (!wait_for_raster(&hud)) return 2;
      if (hud.job.sample.fixed.decoded.median_us!=10000 || hud.job.sample.fixed.error.samples!=1) return 4;
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,2,0,M7_PATH_TIMED,60,120,2,1250002,classic);
    } else {
      hud_draw(&hud,&timing,dev,ctx,d.Width,d.Height,0,0,M7_PATH_TIMED,60,120,2,1250003,classic);
    }
    ID3D11DeviceContext_CopyResource(ctx,(ID3D11Resource*)readback,(ID3D11Resource*)target);
    D3D11_MAPPED_SUBRESOURCE m; OK(ID3D11DeviceContext_Map(ctx,(ID3D11Resource*)readback,0,D3D11_MAP_READ,0,&m));
    unsigned bright=0, background=0;
    for(unsigned y=0;y<d.Height;y++) {
      uint32_t *row=(void*)((uint8_t*)m.pData+y*m.RowPitch);
      for(unsigned x=0;x<d.Width;x++) {
        uint32_t rgb=row[x]&0xffffff;
        // Subpixel glyph antialiasing and linear scaling need not preserve exact ink.
        unsigned r=rgb&255, g=(rgb>>8)&255, b=rgb>>16;
        if (i<2 ? (r>155 && g>155 && b>155) : (r>100 && g>155 && b<30)) ++bright;
        if (rgb==0x1b130f) ++background;
      }
    }
    // Square video has black side bars. Ensure frame after HUD hide is fully clean.
    uint32_t center=((uint32_t*)((uint8_t*)m.pData+1080*m.RowPitch))[1920];
    uint32_t through=((uint32_t*)((uint8_t*)m.pData+55*m.RowPitch))[1600];
    ID3D11DeviceContext_Unmap(ctx,(ID3D11Resource*)readback,0);
    printf("4K HUD %s: text pixels %u, panel pixels %u, video center %08x\n",stages[i],bright,background,center);
    if (center!=video[0] || (i<2 ? (bright<1000 || background<100000) : (through!=video[0] || background || (i==2 ? bright<1000 : bright!=0)))) return 3;
  }
  ID3D11DeviceContext_ClearState(ctx);hud_close(&hud);blit_close(&blit);
  ID3D11RenderTargetView_Release(rt);ID3D11Texture2D_Release(target);ID3D11Texture2D_Release(readback);
  ID3D11DeviceContext_Release(ctx);ID3D11Device_Release(dev);return 0;
}

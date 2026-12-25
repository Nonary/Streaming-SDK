// Application-owned D3D11 device and target. WARP permits offscreen testing.
#define COBJMACROS
#include <d3d11.h>
#include "plugin_draw.h"
#include <stdio.h>
#include <string.h>

enum { WIDTH = 160, HEIGHT = 90 };

int draw(M7PluginManager *manager, const M7OpenV1 *video, void *view) {
    static uint8_t rgba[HEIGHT][WIDTH * 4];
    ID3D11Device *dev = NULL;
    ID3D11DeviceContext *ctx = NULL;
    ID3D11Texture2D *image = NULL, *readable = NULL;
    ID3D11RenderTargetView *target = NULL;
    D3D11_TEXTURE2D_DESC desc = {
        .Width = WIDTH, .Height = HEIGHT, .MipLevels = 1, .ArraySize = 1,
        .Format = DXGI_FORMAT_R8G8B8A8_UNORM, .SampleDesc = {1, 0},
        .BindFlags = D3D11_BIND_RENDER_TARGET
    };
    M7PluginDraw *stage = NULL;
    LARGE_INTEGER freq;
    uint32_t sequence = 0;
    int status = 1;
    if (!QueryPerformanceFrequency(&freq) ||
        FAILED(D3D11CreateDevice(NULL, D3D_DRIVER_TYPE_WARP, NULL, 0, NULL, 0,
                                 D3D11_SDK_VERSION, &dev, NULL, &ctx)) ||
        FAILED(ID3D11Device_CreateTexture2D(dev, &desc, NULL, &image)) ||
        FAILED(ID3D11Device_CreateRenderTargetView(dev, (ID3D11Resource *)image, NULL, &target)))
        goto done;
    desc.BindFlags = 0;
    desc.Usage = D3D11_USAGE_STAGING;
    desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ;
    if (FAILED(ID3D11Device_CreateTexture2D(dev, &desc, NULL, &readable))) goto done;

    stage = m7_draw_open_for(manager, video, dev, view);
    if (!stage) goto done;
    for (;;) {
        size_t n = fread(rgba, 1, sizeof(rgba), stdin);
        if (!n && feof(stdin) && !ferror(stdin)) break;
        if (n != sizeof(rgba)) goto done;
        ID3D11DeviceContext_UpdateSubresource(ctx, (ID3D11Resource *)image, 0, NULL, rgba,
                                              sizeof(rgba[0]), 0);
        M7FrameMeta meta = {.tags = {++sequence}};
        LARGE_INTEGER now;
        if (!QueryPerformanceCounter(&now)) goto done;
        M7DrawFrameV1 frame = {
            .size = sizeof(frame), .epoch = 1, .id = sequence, .frame = &meta,
            .now_us = (uint64_t)(now.QuadPart * (1000000.0 / freq.QuadPart)),
            .width = WIDTH, .height = HEIGHT, .colour = M7_COLOUR_SRGB,
            .picture = {{0,0,1,1}, {0,0,1,1}}, .context = ctx, .target = target,
        };
        if (m7_draw_d3d11(stage, image, &frame) < 0) goto done;

        // Test only. A viewer can rebind its pipeline and present here.
        D3D11_MAPPED_SUBRESOURCE pixels;
        ID3D11DeviceContext_CopyResource(ctx, (ID3D11Resource *)readable, (ID3D11Resource *)image);
        if (FAILED(ID3D11DeviceContext_Map(ctx, (ID3D11Resource *)readable, 0,
                                           D3D11_MAP_READ, 0, &pixels))) goto done;
        for (int y = 0; y < HEIGHT; y++)
            memcpy(rgba[y], (uint8_t *)pixels.pData + y * pixels.RowPitch, sizeof(rgba[y]));
        ID3D11DeviceContext_Unmap(ctx, (ID3D11Resource *)readable, 0);
        if (fwrite(rgba, 1, sizeof(rgba), stdout) != sizeof(rgba)) goto done;
    }
    status = 0;
done:
    if (status) fprintf(stderr, "D3D11 drawing failed at frame %u\n", sequence);
    if (stage) m7_draw_close(stage);
    if (target) ID3D11RenderTargetView_Release(target);
    if (readable) ID3D11Texture2D_Release(readable);
    if (image) ID3D11Texture2D_Release(image);
    if (ctx) ID3D11DeviceContext_Release(ctx);
    if (dev) ID3D11Device_Release(dev);
    return status;
}

#pragma once
// Small helpers shared by the examples. The public API only supplies the
// backend and borrowed handles. A real plugin can use its own GL/D3D code.
#ifdef _WIN32
#include "draw_d3d11.h"
typedef ID3D11Device DrawDevice;
typedef ID3D11ShaderResourceView *QuadTexture;

static inline QuadTexture quad_upload(DrawDevice *device, const uint32_t *pixels, int w, int h) {
    D3D11_TEXTURE2D_DESC d = {.Width = w, .Height = h, .MipLevels = 1, .ArraySize = 1,
        .Format = DXGI_FORMAT_R8G8B8A8_UNORM, .SampleDesc = {1, 0}, .BindFlags = D3D11_BIND_SHADER_RESOURCE};
    D3D11_SUBRESOURCE_DATA data = {pixels, w * 4, 0};
    ID3D11Texture2D *texture = NULL;
    QuadTexture view = NULL;
    if (SUCCEEDED(ID3D11Device_CreateTexture2D(device, &d, &data, &texture))) {
        ID3D11Device_CreateShaderResourceView(device, (ID3D11Resource *)texture, NULL, &view);
        ID3D11Texture2D_Release(texture);
    }
    return view;
}
static inline void quad_release(QuadTexture view) {
    if (view) ID3D11ShaderResourceView_Release(view);
}
static inline void quad_clear(const M7DrawFrameV1 *frame, const float color[4]) {
    ID3D11DeviceContext *ctx = (ID3D11DeviceContext *)frame->context;
    ID3D11DeviceContext_ClearRenderTargetView(ctx, (ID3D11RenderTargetView *)frame->target, color);
}
#else
#include "quad_gl.h"
typedef void DrawDevice;
typedef void *QuadTexture;

// Small, static RGBA icons in top-down row order. Restore SDL's bindings
// because this is called at open, outside a draw callback.
static inline QuadTexture quad_upload(DrawDevice *device, const uint32_t *pixels, int w, int h) {
    (void)device;
    GLint texture, pbo, line, skip_x, skip_y;
    glGetIntegerv(GL_TEXTURE_BINDING_2D, &texture);
    glGetIntegerv(GL_PIXEL_UNPACK_BUFFER_BINDING, &pbo);
    glGetIntegerv(GL_UNPACK_ROW_LENGTH, &line);
    glGetIntegerv(GL_UNPACK_SKIP_PIXELS, &skip_x);
    glGetIntegerv(GL_UNPACK_SKIP_ROWS, &skip_y);
    glBindBuffer(GL_PIXEL_UNPACK_BUFFER, 0);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
    glPixelStorei(GL_UNPACK_SKIP_PIXELS, 0);
    glPixelStorei(GL_UNPACK_SKIP_ROWS, 0);
    GLuint name;
    glGenTextures(1, &name);
    glBindTexture(GL_TEXTURE_2D, name);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
    for (int y = 0; y < h; ++y)
        glTexSubImage2D(GL_TEXTURE_2D, 0, 0, h-1-y, w, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixels + y*w);
    glBindTexture(GL_TEXTURE_2D, texture);
    glBindBuffer(GL_PIXEL_UNPACK_BUFFER, pbo);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, line);
    glPixelStorei(GL_UNPACK_SKIP_PIXELS, skip_x);
    glPixelStorei(GL_UNPACK_SKIP_ROWS, skip_y);
    return (void *)(uintptr_t)name;
}
static inline void quad_release(QuadTexture view) {
    GLuint id = (GLuint)(uintptr_t)view;
    glDeleteTextures(1, &id);
}
static inline void quad_clear(const M7DrawFrameV1 *frame, const float color[4]) {
    (void)frame;
#ifdef M7_GL21
    GLfloat saved[4];
    glGetFloatv(GL_COLOR_CLEAR_VALUE, saved);
    glClearColor(color[0], color[1], color[2], color[3]);
    glClear(GL_COLOR_BUFFER_BIT);
    glClearColor(saved[0], saved[1], saved[2], saved[3]);
#else
    glClearBufferfv(GL_COLOR, 0, color);
#endif
}
#endif

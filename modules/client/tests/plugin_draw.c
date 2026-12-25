// A real package with a failing wrapper plus four unchanged SDK examples.
#undef NDEBUG
#include <assert.h>
#include "plugin_draw.h"

#ifdef FAIL_EFFECT
static const M7SupportedV1 *ready;
M7_MEDIA_EXPORT int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
    ready = !strcmp(contract, "video-draw/1") && count == 1 &&
            !strcmp(next->id, "core.video-draw.warm") && next->context ? next : NULL;
    return ready ? 0 : -1;
}
static void *start(const M7OpenV1 *info) {
    assert(ready && info->size >= sizeof(M7DrawOpenV1));
    return &ready;
}
static void finish(void *context) {
    // Even a disabled wrapper is allowed to read its borrow until close.
    assert(context == &ready && ready && ready->context);
    assert(!strcmp(ready->id, "core.video-draw.warm"));
    ready = NULL;
}
static int32_t redraw(void *context, uint64_t now) { return context == &ready && now > 0; }
static int32_t fail(void *context, const M7DrawFrameV1 *frame) {
    assert(context == &ready && frame->id <= 4);
    assert(m7_find_image(frame, M7_IMAGE_PICTURE, NULL));
    assert(m7_find_image(frame, M7_IMAGE_SOURCE, "core.video-source.pattern"));
    const M7ImageV1 *last = m7_find_image(frame, M7_IMAGE_PREVIOUS, NULL);
    // The generated redraw at 2 cannot replace frame 1. A reset precedes 4.
    if (frame->id == 2 || frame->id == 3) assert(last && last->id == 1);
    else assert(!last);
    return frame->id == 4 ? -1 : 0;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7DrawMediaV1 table = {
        .base = {.version = M7_MEDIA_ABI, .size = sizeof(table), .id = "core.video-draw.fail",
                 .contract = "video-draw/1", .capabilities = M7_DRAW_PREVIOUS,
                 .open = start, .close = finish},
        .effect = fail, .redraw = redraw
    };
    return &table.base;
}
#else
#include <SDL.h>
#include <stdio.h>
#include "../draw_gl_api.h"
#include "../draw_gl.h"

// Exercise the raw table API as a custom compositor would. The wrapper uses
// the address of its borrowed M7SupportedV1 pointer as its test context.
static void check_borrow(M7PluginManager *manager, SDL_Renderer *renderer, M7OpenV1 info) {
    void *stage = m7_gl_open(renderer);
    assert(stage);
    M7DrawOpenV1 args = {.base = info, .device = m7_gl_device(stage)};
    args.base.size = sizeof(args);
#ifdef M7_GL21
    args.backend = M7_DRAW_GL21;
#else
    args.backend = M7_GL_ES ? M7_DRAW_GLES : M7_DRAW_OPENGL;
#endif
    M7PluginSession *s = m7_plugins_open(manager, "video-draw/1", &args.base);
    assert(s);
    int32_t front = m7_plugins_claim(s, "picture.effect", 0);
    int32_t next = m7_plugins_claim(s, "picture.effect", 1);
    assert(front >= 0 && next >= 0 && front != next);
    void *ctx = NULL;
    const M7MediaV1 *table = m7_plugins_get(s, front, &ctx);
    assert(table && ctx && !strcmp(table->id, "core.video-draw.fail"));
    const M7SupportedV1 *borrow = *(const M7SupportedV1 **)ctx;
    void *before = NULL;
    assert(borrow && m7_plugins_get(s, next, &before) == borrow->table);
    assert(before && before == borrow->context);
    assert(m7_plugins_disable(s, front) == 1);
    assert(m7_plugins_claim(s, "picture.effect", 0) == next);
    assert(!m7_plugins_get(s, front, &ctx) && !ctx);
    assert(m7_plugins_get(s, next, &ctx) == borrow->table && ctx == before);
    m7_plugins_close(s);
    m7_gl_close(stage);
}

enum { W = 128, H = 64 };
static void pixel(int x, int y, int r, int g, int b) {
    uint8_t rgb[4];
    glReadPixels(x, H - 1 - y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, rgb);
    assert(glGetError() == GL_NO_ERROR);
    assert(abs(rgb[0]-r) <= 1 && abs(rgb[1]-g) <= 1 && abs(rgb[2]-b) <= 1);
}

int main(int argc, char **argv) {
    assert(argc == 4);
    M7OpenV1 info = {.size = sizeof(info), .width = W, .height = H, .fps = 60, .format = 1};
    M7PluginManager *manager = m7_plugins_create("draw-test", "1.0.0", argv[1], argv[2]);
    assert(manager);
    M7PluginDraw *draw = m7_draw_open(manager, &info, NULL);
    assert(draw && !m7_draw_count(draw));
    assert(!m7_draw_sdl(draw, NULL, 0, 0, 0) && !m7_draw_redraw(draw, 0));
    m7_draw_reset(draw);
    m7_draw_close(draw);
    m7_plugins_destroy(manager);

    assert(SDL_Init(SDL_INIT_VIDEO) == 0);
#if M7_GL_ES
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_PROFILE_MASK, SDL_GL_CONTEXT_PROFILE_ES);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MAJOR_VERSION, 3);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MINOR_VERSION, 0);
#endif
    SDL_Window *window = SDL_CreateWindow("draw", 0, 0, W, H, SDL_WINDOW_OPENGL | SDL_WINDOW_HIDDEN);
    assert(window);
    SDL_Renderer *renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_ACCELERATED);
    assert(renderer);
    SDL_SetRenderDrawColor(renderer, 255, 255, 255, 255);
    assert(!SDL_RenderClear(renderer));
    manager = m7_plugins_create("draw-test", "1.0.0", argv[1], argv[3]);
    assert(manager);
    assert(!m7_draw_open(manager, &info, NULL));
    check_borrow(manager, renderer, info);
    draw = m7_draw_open(manager, &info, renderer);
    if (!draw) fprintf(stderr, "%s\n", m7_plugins_error());
    assert(draw && m7_draw_count(draw) == 4 && m7_draw_redraw(draw, 1) == 1);
    m7_plugins_destroy(manager); // sessions retain their libraries
    M7FrameMeta meta = {0};
    for (int i = 1; i <= 4; ++i) {
        if (i == 4) m7_draw_reset(draw);
        meta.tags[0] = i == 2 ? 0 : i;
        assert(!SDL_RenderClear(renderer));
        assert(!m7_draw_sdl(draw, &meta, i, 1000 * i, 0));
    }
    assert(m7_draw_count(draw) == 3 && !m7_draw_redraw(draw, 5000));
    pixel(10, 22, 255, 255, 255); // failed wrapper leaves original intact
    pixel(112, 22, 0, 192, 0);   // source and layer still run
    for (int i = 5; i <= 6; ++i) {
        assert(!SDL_RenderClear(renderer));
        meta.tags[0] = i;
        assert(!m7_draw_sdl(draw, &meta, i, 1000 * i, 0));
        M7ViewportV1 v = m7_draw_viewport(draw);
        assert(v.source[0] == .25f && v.destination[1] == .25f && v.destination[2] == .5f);
        pixel(10, 9, 0, 0, 0);       // fitted into the left half
        pixel(10, 25, 255, 255, 128); // Warm took over
        pixel(112, 42, 0, 0, 192);
        m7_draw_reset(draw);
        assert(m7_draw_viewport(draw).source[0] == 0);
    }
    m7_draw_close(draw);
    fprintf(stderr, "Drawing fallback and source composition passed on GL %s\n", glGetString(GL_VERSION));
    SDL_DestroyRenderer(renderer);
    SDL_DestroyWindow(window);
    SDL_Quit();
}
#endif

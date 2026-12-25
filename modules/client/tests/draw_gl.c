// Software GL smoke test of the public examples and the runtime stage.
#include "../draw_gl_api.h"
#include <assert.h>
#include <stdio.h>
#include "../draw_gl.h"

extern const M7MediaV1 *zoom(void), *warm(void), *split(void), *pattern(void), *vignette(void);
extern const M7MediaV1 *get_cursor(const char *), *get_menu(const char *);
extern int32_t m7_support_v1(const char *, const M7SupportedV1 *, uint32_t);
enum { W = 128, H = 64 };

static void pixel(int x, int y, int r, int g, int b) {
    GLubyte p[4] = {0};
    glReadPixels(x, H-1-y, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, p);
    assert(glGetError() == GL_NO_ERROR);
    if (abs(p[0]-r)>1 || abs(p[1]-g)>1 || abs(p[2]-b)>1) {
        fprintf(stderr, "pixel %d,%d: %d %d %d != %d %d %d\n", x,y,p[0],p[1],p[2],r,g,b);
        abort();
    }
}

static int overlay(void *ctx, const M7DrawFrameV1 *frame, M7LayerV1 *layer) {
    assert(frame->context == SDL_GL_GetCurrentContext());
    assert(!glIsEnabled(GL_BLEND) && !glIsEnabled(GL_SCISSOR_TEST));
    assert(m7_find_image(frame, M7_IMAGE_PICTURE, NULL));
    GLint fbo;
    glGetIntegerv(M7_DRAW_BINDING, &fbo);
    assert((uintptr_t)fbo == (uintptr_t)frame->target);
    *layer = (M7LayerV1){.size = sizeof(*layer), .flags = M7_LAYER_POINTER, .area = {-.5f, 0, 1, .25f}};
    const float *c = ctx;
    glClearColor(c[0], c[1], c[2], .5f);
    glClear(GL_COLOR_BUFFER_BIT);
    glEnable(GL_SCISSOR_TEST);
    glEnable(GL_BLEND);
    glActiveTexture(GL_TEXTURE2);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
    return 1;
}

// Exercise odd row padding and ES 3.0's lack of native BGRA uploads.
static int bgra(void *context, uint64_t now, M7SourceImageV1 *image) {
    (void)context; (void)now;
    static const uint8_t pixels[10] = {128, 0, 32, 255, 0, 64, 0, 192, 255, 0};
    image->width = 1;
    image->height = 2;
    image->format = M7_SOURCE_BGRA8;
    image->stride = 5;
    image->pixels = pixels;
    image->id = 2;
    return 1;
}

static int history(void *ctx, const M7DrawFrameV1 *frame) {
    const M7ImageV1 *last = m7_find_image(frame, M7_IMAGE_PREVIOUS, NULL);
    assert((last ? last->id : 0) == *(uint64_t *)ctx);
    glClearColor(1, 0, 1, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    return 0; // these pixels must not be composited
}

int main(void) {
    if (SDL_Init(SDL_INIT_VIDEO)) { fprintf(stderr, "%s\n", SDL_GetError()); return 1; }
#if M7_GL_ES
    // Exercise an RGB default framebuffer with the stage's RGBA textures.
    SDL_GL_SetAttribute(SDL_GL_ALPHA_SIZE, 0);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_PROFILE_MASK, SDL_GL_CONTEXT_PROFILE_ES);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MAJOR_VERSION, 3);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MINOR_VERSION, 0);
#endif
    SDL_Window *window = SDL_CreateWindow("draw", 0, 0, W, H, SDL_WINDOW_OPENGL | SDL_WINDOW_HIDDEN);
    if (!window) { fprintf(stderr, "%s\n", SDL_GetError()); return 1; }
    SDL_Renderer *renderer = SDL_CreateRenderer(window, -1, SDL_RENDERER_ACCELERATED);
    if (!renderer) { fprintf(stderr, "%s\n", SDL_GetError()); return 1; }
    SDL_SetRenderDrawColor(renderer, 255, 255, 255, 255);
    assert(!SDL_RenderClear(renderer));
    void *stage = m7_gl_open(renderer);
    assert(stage);
    fprintf(stderr, "OpenGL %s, %s\n", glGetString(GL_VERSION), glGetString(GL_RENDERER));
#ifdef M7_GL21
    const int backend = M7_DRAW_GL21;
#else
    const int backend = M7_GL_ES ? M7_DRAW_GLES : M7_DRAW_OPENGL;
#endif
    M7DrawOpenV1 info = {.base = {.size = sizeof(info), .width = W, .height = H, .fps = 60},
        .backend = backend, .device = m7_gl_device(stage)};
    const M7DrawMediaV1 *a = (const M7DrawMediaV1 *)warm(), *b = (const M7DrawMediaV1 *)split();
    const M7DrawMediaV1 *z = (const M7DrawMediaV1 *)zoom();
    const M7SourceMediaV1 *p = (const M7SourceMediaV1 *)pattern();
    void *za = z->base.open(&info.base), *aa = a->base.open(&info.base);
    void *ba = b->base.open(&info.base), *pa = p->base.open(&info.base);
    assert(za && aa && ba && pa);
    LayerInput layers[] = {{.context = ba, .run = b->layer, .id = b->base.id}};
    SourceInput sources[] = {{.context = pa, .read = p->read, .name = p->base.id}};
    M7FrameMeta meta = {.tags = {1}};
    M7ViewportV1 all = {{0,0,1,1}, {0,0,1,1}};
    DrawInputs in = {.effect = {.context = aa, .id = a->base.id, .run = a->effect},
        .layer = layers, .layers = 1, .source = sources, .sources = 1, .view = all};
    assert(m7_gl_draw(stage, &in, &meta, 1, 1000, 0));
    assert(in.ran && in.effect.result == 1 && layers[0].result == 1 && sources[0].result == 1);
    pixel(10, 10, 255,255,128);
    pixel(100, 10, 0,192,0);
    pixel(100, 50, 0,0,192);
    assert(!SDL_RenderClear(renderer));
    SDL_SetRenderDrawColor(renderer, 255, 0, 0, 255);
    assert(!SDL_RenderFillRect(renderer, &(SDL_Rect){0,0,W/4,H}));
    z->viewport(za, &in.view);
    b->viewport(ba, &in.view);
    in.moves = 1;
    assert(m7_gl_draw(stage, &in, &meta, 2, 2000, 0));
    assert(layers[0].result == 0); // cached source layer persists
    assert(in.shown.destination[1] == .25f && in.shown.destination[3] == .5f);
    pixel(10, 8, 0,0,0);
    pixel(10, 30, 255,255,128);
    pixel(100, 10, 0,192,0);

    sources[0].read = bgra;
    assert(!SDL_RenderClear(renderer));
    assert(m7_gl_draw(stage, &in, &meta, 3, 3000, 0));
    assert(sources[0].result == 1 && layers[0].result == 1);
    pixel(100, 8, 32,0,128);
    pixel(100, 56, 192,0,64);

    // The wrapper can supply its own target to the warm effect.
    M7SupportedV1 support = {sizeof(support), a->base.id, a->base.contract, "1.0.0", a, aa};
    assert(!m7_support_v1("video-draw/1", &support, 1));
    const M7DrawMediaV1 *v = (const M7DrawMediaV1 *)vignette();
    void *va = v->base.open(&info.base);
    assert(va);
    in = (DrawInputs){.effect = {.context = va, .id = v->base.id, .run = v->effect}, .view = all};
    SDL_SetRenderDrawColor(renderer, 255, 255, 255, 255);
    assert(!SDL_RenderClear(renderer));
    assert(m7_gl_draw(stage, &in, &meta, 3, 3000, 0));
    pixel(64, 32, 255,255,128);
    pixel(0, 0, 57,57,28);
    v->base.close(va);

    // Two libraries each implement both desktop input and drawing.
    const M7DrawMediaV1 *cursor = (const M7DrawMediaV1 *)get_cursor("video-draw/1");
    const M7DrawMediaV1 *menu = (const M7DrawMediaV1 *)get_menu("video-draw/1");
    const M7MediaV1 *watch = get_cursor("desktop-input/1"), *keys = get_menu("desktop-input/1");
    void *wc = watch->open(&info.base), *kc = keys->open(&info.base);
    LayerInput widgets[] = {
        {.id = cursor->base.id, .context = cursor->base.open(&info.base), .run = cursor->layer},
        {.id = menu->base.id, .context = menu->base.open(&info.base), .run = menu->layer},
    };
    assert(wc && kc && widgets[0].context && widgets[1].context);
    in = (DrawInputs){.view = all, .layer = widgets, .layers = 2};
    assert(keys->desktop(kc, &(M7DesktopEventV1){.kind = M7_KEY_DOWN, .code = 65}, NULL, 0) == 0);
    assert(watch->desktop(wc, &(M7DesktopEventV1){.kind = M7_MOUSE_MOVE, .x = 50, .y = 16,
        .width = W, .height = H, .flags = M7_ABSOLUTE_POINTER}, NULL, 0) == M7_DESKTOP_DEFAULT);
    assert(menu->redraw(widgets[1].context, 0) && cursor->redraw(widgets[0].context, 0));
    assert(!SDL_RenderClear(renderer));
    assert(m7_gl_draw(stage, &in, &meta, 4, 4000, 0));
    assert(widgets[0].order == 1 && widgets[1].shown == (M7_LAYER_POINTER | M7_LAYER_FOCUS));
    pixel(52, 28, 255,255,255);
    pixel(72, 20, 64,128,192);
    pixel(72, 32, 32,48,64);
    cursor->base.close(widgets[0].context);
    menu->base.close(widgets[1].context);
    keys->close(kc);
    watch->close(wc);

    // Verify inter-plugin state isolation, premultiplied blending, hit boxes
    // and pointer-driven stacking over the same area.
    float red[] = {.5f,0,0}, green[] = {0,.5f,0};
    LayerInput panels[] = {
        {.id = "b", .context = green, .run = overlay, .flags = M7_DRAW_PICTURE},
        {.id = "a", .context = red, .run = overlay, .flags = M7_DRAW_PICTURE}
    };
    in = (DrawInputs){.layer = panels, .layers = 2, .view = all};
    SDL_SetRenderDrawColor(renderer, 0, 0, 0, 255);
    assert(!SDL_RenderClear(renderer) && !SDL_RenderFlush(renderer));
    glPixelStorei(GL_UNPACK_ALIGNMENT, 8);
    glActiveTexture(GL_TEXTURE1);
    assert(m7_gl_draw(stage, &in, &meta, 3, 3000, 0));
    GLint test;
    glGetIntegerv(GL_ACTIVE_TEXTURE, &test);
    assert(test == GL_TEXTURE1);
    glGetIntegerv(GL_UNPACK_ALIGNMENT, &test);
    assert(test == 8);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    glActiveTexture(GL_TEXTURE0);
    assert(panels[0].order == 1 && panels[0].shown == M7_LAYER_POINTER);
    assert(panels[0].area[0] == 0 && panels[0].area[2] == .5f);
    pixel(10, 8, 64,128,0);
    pixel(10, 45, 0,0,0);
    assert(!SDL_RenderClear(renderer));
    panels[1].raise = 1;
    assert(m7_gl_draw(stage, &in, &meta, 4, 4000, 0));
    assert(panels[1].order == 1);
    pixel(10, 8, 128,64,0);

    // Generated pictures must never replace the last real picture.
    uint64_t last = 0;
    in = (DrawInputs){.effect = {.context = &last, .id = "history", .run = history,
        .flags = M7_DRAW_PREVIOUS}, .view = all};
    assert(!SDL_RenderClear(renderer));
    assert(m7_gl_draw(stage, &in, &meta, 5, 5000, 0));
    last = 5;
    assert(m7_gl_draw(stage, &in, &(M7FrameMeta){0}, 6, 6000, 0));
    assert(m7_gl_draw(stage, &in, &meta, 7, 7000, 0));
    m7_gl_reset(stage);
    last = 0;
    assert(m7_gl_draw(stage, &in, &meta, 8, 8000, 0));
    pixel(10, 8, 0,0,0);
    z->base.close(za);
    a->base.close(aa);
    b->base.close(ba);
    p->base.close(pa);
    m7_gl_close(stage);
    assert(glGetError() == GL_NO_ERROR);
    SDL_DestroyRenderer(renderer);
    SDL_DestroyWindow(window);
    SDL_Quit();
    puts("OpenGL draw, source, crop, blend, input, history and state checks passed.");
}

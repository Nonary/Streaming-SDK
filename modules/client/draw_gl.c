// GPU-only compositor between the SDL/FSR picture and the HUD. SDL owns the
// context, back buffer, presentation clock and swap. No readbacks or finishes.
#include "draw_gl_api.h"
#include <math.h>
#include <stdlib.h>
#include "draw_gl.h"

typedef struct {
    GLuint texture, fbo;
    int w, h;
    uint64_t id;
    char owner[65]; // package IDs are at most 64 bytes
} Image;

typedef struct {
    Image surface;
    M7LayerV1 state;
    uint64_t raised;
    LayerInput *input;
} Layer;

typedef struct {
    SDL_Renderer *renderer;
    SDL_GLContext context;
    GLuint program, vao;
    GLint crop;
    int width, height;
    uint32_t epoch;
    uint64_t tick;
    Image history, picture, effect, upload, spare;
    Image sources[M7_MAX_SOURCES];
    Layer layers[M7_MAX_DRAWS];
    GLuint timestamps[2];
    char measured[65];
    unsigned turn;
} Stage;

static const GLenum switches[] = {
    GL_BLEND, GL_SCISSOR_TEST, GL_DEPTH_TEST, GL_STENCIL_TEST, GL_CULL_FACE,
#ifndef M7_GL21
    GL_RASTERIZER_DISCARD,
#if !M7_GL_ES
    GL_FRAMEBUFFER_SRGB, GL_COLOR_LOGIC_OP,
#endif
#endif
};
enum { UNITS = 3, SWITCHES = sizeof(switches) / sizeof(switches[0]) };

typedef struct {
    GLint read, draw, program, vao, active, array, unpack;
    GLint viewport[4], scissor[4], tex[UNITS], sampler[UNITS];
    GLint alignment, line, skip_x, skip_y;
    GLint src_rgb, src_alpha, dst_rgb, dst_alpha, eq_rgb, eq_alpha;
    GLfloat clear[4];
    GLboolean mask[4], enabled[SWITCHES];
} State;

static void save(State *s) {
    glGetIntegerv(M7_DRAW_BINDING, &s->draw);
    glGetIntegerv(M7_READ_BINDING, &s->read);
    glGetIntegerv(GL_CURRENT_PROGRAM, &s->program);
#ifndef M7_GL21
    glGetIntegerv(GL_VERTEX_ARRAY_BINDING, &s->vao);
#endif
    glGetIntegerv(GL_ARRAY_BUFFER_BINDING, &s->array);
    glGetIntegerv(GL_PIXEL_UNPACK_BUFFER_BINDING, &s->unpack);
    glGetIntegerv(GL_VIEWPORT, s->viewport);
    glGetIntegerv(GL_SCISSOR_BOX, s->scissor);
    glGetIntegerv(GL_ACTIVE_TEXTURE, &s->active);
    for (int i = 0; i < UNITS; i++) {
        glActiveTexture(GL_TEXTURE0 + i);
        glGetIntegerv(GL_TEXTURE_BINDING_2D, &s->tex[i]);
#ifndef M7_GL21
        glGetIntegerv(GL_SAMPLER_BINDING, &s->sampler[i]);
#endif
    }
    glGetIntegerv(GL_UNPACK_ALIGNMENT, &s->alignment);
    glGetIntegerv(GL_UNPACK_ROW_LENGTH, &s->line);
    glGetIntegerv(GL_UNPACK_SKIP_PIXELS, &s->skip_x);
    glGetIntegerv(GL_UNPACK_SKIP_ROWS, &s->skip_y);
    glGetIntegerv(GL_BLEND_SRC_RGB, &s->src_rgb);
    glGetIntegerv(GL_BLEND_SRC_ALPHA, &s->src_alpha);
    glGetIntegerv(GL_BLEND_DST_RGB, &s->dst_rgb);
    glGetIntegerv(GL_BLEND_DST_ALPHA, &s->dst_alpha);
    glGetIntegerv(GL_BLEND_EQUATION_RGB, &s->eq_rgb);
    glGetIntegerv(GL_BLEND_EQUATION_ALPHA, &s->eq_alpha);
    glGetFloatv(GL_COLOR_CLEAR_VALUE, s->clear);
    glGetBooleanv(GL_COLOR_WRITEMASK, s->mask);
    for (int i = 0; i < SWITCHES; i++) s->enabled[i] = glIsEnabled(switches[i]);
}

static void restore(const State *s) {
    glBindFramebuffer(M7_DRAW_FBO, s->draw);
    glBindFramebuffer(M7_READ_FBO, s->read);
    glUseProgram(s->program);
#ifndef M7_GL21
    glBindVertexArray(s->vao);
#endif
    glBindBuffer(GL_ARRAY_BUFFER, s->array);
    glBindBuffer(GL_PIXEL_UNPACK_BUFFER, s->unpack);
    glViewport(s->viewport[0], s->viewport[1], s->viewport[2], s->viewport[3]);
    glScissor(s->scissor[0], s->scissor[1], s->scissor[2], s->scissor[3]);
    for (int i = 0; i < UNITS; i++) {
        glActiveTexture(GL_TEXTURE0 + i);
        glBindTexture(GL_TEXTURE_2D, s->tex[i]);
#ifndef M7_GL21
        glBindSampler(i, s->sampler[i]);
#endif
    }
    glActiveTexture(s->active);
    glPixelStorei(GL_UNPACK_ALIGNMENT, s->alignment);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, s->line);
    glPixelStorei(GL_UNPACK_SKIP_PIXELS, s->skip_x);
    glPixelStorei(GL_UNPACK_SKIP_ROWS, s->skip_y);
    glBlendFuncSeparate(s->src_rgb, s->dst_rgb, s->src_alpha, s->dst_alpha);
    glBlendEquationSeparate(s->eq_rgb, s->eq_alpha);
    glClearColor(s->clear[0], s->clear[1], s->clear[2], s->clear[3]);
    glColorMask(s->mask[0], s->mask[1], s->mask[2], s->mask[3]);
    for (int i = 0; i < SWITCHES; i++) {
        if (s->enabled[i]) glEnable(switches[i]); else glDisable(switches[i]);
    }
}

// Restore the documented GL subset between plugins as well as before SDL.
static void bind_target(const Stage *s, GLuint fbo) {
    for (int i = 0; i < SWITCHES; i++) glDisable(switches[i]);
    for (int i = UNITS - 1; i >= 0; i--) {
        glActiveTexture(GL_TEXTURE0 + i);
        glBindTexture(GL_TEXTURE_2D, 0);
#ifndef M7_GL21
        glBindSampler(i, 0);
#endif
    }
    glUseProgram(0);
#ifndef M7_GL21
    glBindVertexArray(0);
#endif
    glBindBuffer(GL_ARRAY_BUFFER, 0);
    glBindBuffer(GL_PIXEL_UNPACK_BUFFER, 0);
    glPixelStorei(GL_UNPACK_ALIGNMENT, 4);
    glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
    glPixelStorei(GL_UNPACK_SKIP_PIXELS, 0);
    glPixelStorei(GL_UNPACK_SKIP_ROWS, 0);
    glColorMask(GL_TRUE, GL_TRUE, GL_TRUE, GL_TRUE);
    glClearColor(0, 0, 0, 0);
    glBlendEquation(GL_FUNC_ADD);
    glBlendFunc(GL_ONE, GL_ZERO);
    glBindFramebuffer(M7_FBO, fbo);
    glViewport(0, 0, s->width, s->height);
    glScissor(0, 0, s->width, s->height);
}

static void release(Image *image) {
    glDeleteFramebuffers(1, &image->fbo);
    glDeleteTextures(1, &image->texture);
    *image = (Image){0};
}

static int ensure(Image *image, int w, int h) {
    if (image->texture && image->w == w && image->h == h) return 1;
    release(image);
    glGenTextures(1, &image->texture);
    glBindTexture(GL_TEXTURE_2D, image->texture);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA8, w, h, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
    glGenFramebuffers(1, &image->fbo);
    glBindFramebuffer(M7_DRAW_FBO, image->fbo);
    glFramebufferTexture2D(M7_DRAW_FBO, M7_COLOR, GL_TEXTURE_2D, image->texture, 0);
    if (!image->fbo || !image->texture ||
        glCheckFramebufferStatus(M7_DRAW_FBO) != M7_COMPLETE) {
        release(image);
        return 0;
    }
    image->w = w;
    image->h = h;
    return 1;
}

static void shader(GLuint program, GLenum kind, const char *body) {
    GLuint id = glCreateShader(kind);
    glShaderSource(id, 1, &body, NULL);
    glCompileShader(id);
    glAttachShader(program, id);
    glDeleteShader(id);
}

void *m7_gl_open(SDL_Renderer *renderer) {
    if (!renderer || !SDL_FlushRenderer(renderer) || !SDL_GL_GetCurrentContext()) return NULL;
#ifdef M7_GL21
    if (!SDL_GL_ExtensionSupported("GL_EXT_framebuffer_object")) return NULL;
#else
    GLint major = 0, minor = 0;
    glGetIntegerv(GL_MAJOR_VERSION, &major);
    glGetIntegerv(GL_MINOR_VERSION, &minor);
    if (major < 3 || (!M7_GL_ES && major == 3 && minor < 3)) return NULL;
#endif
    Stage *s = calloc(1, sizeof(*s));
    if (!s) return NULL;
    s->renderer = renderer;
    s->context = SDL_GL_GetCurrentContext();
    s->program = glCreateProgram();
#ifdef M7_GL21
    shader(s->program, GL_VERTEX_SHADER, M7_GL_SHADER
        "varying vec2 uv; uniform vec4 crop;"
        "void main(){ gl_Position = vec4(2.*gl_Vertex.xy-1.,0.,1.);"
        "uv = crop.xy + gl_Vertex.xy * crop.zw; }");
    shader(s->program, GL_FRAGMENT_SHADER, M7_GL_SHADER
        "varying vec2 uv; uniform sampler2D picture;"
        "void main(){ gl_FragColor = texture2D(picture,uv); }");
#else
    shader(s->program, GL_VERTEX_SHADER,
        M7_GL_SHADER
        "out vec2 uv; uniform vec4 crop;"
        "void main(){ vec2 p = vec2((gl_VertexID << 1) & 2, gl_VertexID & 2);"
        "gl_Position = vec4(2.*p-1.,0.,1.); uv = crop.xy + p * crop.zw; }");
    shader(s->program, GL_FRAGMENT_SHADER,
        M7_GL_SHADER
        "in vec2 uv; out vec4 color; uniform sampler2D picture;"
        "void main(){ color = texture(picture,uv); }");
#endif
    glLinkProgram(s->program);
    GLint linked = 0;
    glGetProgramiv(s->program, GL_LINK_STATUS, &linked);
#ifndef M7_GL21
    glGenVertexArrays(1, &s->vao);
    if (!s->vao) linked = 0;
#endif
    if (!linked) {
        m7_gl_close(s);
        return NULL;
    }
#if M7_GL_TIMERS
    GLint bits = 0;
    glGetQueryiv(GL_TIMESTAMP, GL_QUERY_COUNTER_BITS, &bits);
    if (bits > 0) glGenQueries(2, s->timestamps);
#endif
    s->crop = glGetUniformLocation(s->program, "crop");
    return s;
}

void *m7_gl_device(void *stage) { return ((Stage *)stage)->context; }

void m7_gl_reset(void *stage) {
    Stage *s = stage;
    s->epoch++;
    s->measured[0] = 0;
    // A reset may rewind source IDs or change the size of a layer.
    for (int i = 0; i < M7_MAX_DRAWS; ++i) release(&s->layers[i].surface);
    for (int i = 0; i < M7_MAX_SOURCES; ++i) release(&s->sources[i]);
    release(&s->history);
}

void m7_gl_close(void *stage) {
    Stage *s = stage;
    if (!s) return;
    m7_gl_reset(s);
#if M7_GL_TIMERS
    glDeleteQueries(2, s->timestamps);
#endif
    release(&s->upload);
    release(&s->picture);
    release(&s->effect);
    release(&s->spare);
    glDeleteProgram(s->program);
#ifndef M7_GL21
    glDeleteVertexArrays(1, &s->vao);
#endif
    free(s);
}

static void blit(const Stage *s, GLuint texture, const float part[4]) {
    glBindTexture(GL_TEXTURE_2D, texture);
#ifndef M7_GL21
    glBindVertexArray(s->vao);
#endif
    glUseProgram(s->program);
    glUniform4f(s->crop, part[0], 1.f - part[1] - part[3], part[2], part[3]);
#ifdef M7_GL21
    glBegin(GL_TRIANGLES);
    glVertex2f(0, 0);
    glVertex2f(2, 0);
    glVertex2f(0, 2);
    glEnd();
#else
    glDrawArrays(GL_TRIANGLES, 0, 3);
#endif
}

static void *handle(GLuint name) { return (void *)(uintptr_t)name; }

static M7ImageV1 picture(const Image *image, const float area[4], uint32_t kind) {
    M7ImageV1 result = {.kind = kind, .width = image->w, .height = image->h,
        .colour = M7_COLOUR_SRGB, .id = image->id, .texture = handle(image->texture),
        .view = handle(image->texture)};
    memcpy(result.content, area, sizeof(result.content));
    return result;
}

// Never key cached images just by position: an earlier plugin may have failed.
static int source(Stage *s, Image *slot, SourceInput *in, uint64_t now, M7ImageV1 *out) {
    M7SourceImageV1 image = {.size = sizeof(image)};
    if (strlen(in->name) >= sizeof(slot->owner)) return -1;
    int result = in->read(in->context, now, &image);
    bind_target(s, 0);
    if (result <= 0) return result;
    if (result != 1 || !image.width || !image.height || image.width > M7_MAX_SOURCE_EDGE ||
        image.height > M7_MAX_SOURCE_EDGE || !image.pixels == !image.view) return -1;
    *out = (M7ImageV1){.kind = M7_IMAGE_SOURCE, .width = image.width, .height = image.height,
        .name = in->name, .colour = M7_COLOUR_SRGB, .id = image.id, .content = {0, 0, 1, 1},
        .texture = image.view, .view = image.view};
    if (image.view) return (uintptr_t)image.view <= UINT32_MAX &&
        glIsTexture((GLuint)(uintptr_t)image.view) ? 1 : -1;
    if ((image.format != M7_SOURCE_RGBA8 && image.format != M7_SOURCE_BGRA8) ||
        image.stride < image.width * 4 || image.stride > SIZE_MAX / image.height) return -1;
    int w = image.width, h = image.height;
    if (strcmp(slot->owner, in->name) || slot->id != image.id || slot->w != w || slot->h != h) {
        if (!ensure(slot, w, h) || !ensure(&s->upload, w, h)) return 0;
        GLenum format = GL_RGBA;
#if !M7_GL_ES
        if (image.format == M7_SOURCE_BGRA8) format = GL_BGRA;
#endif
        glBindTexture(GL_TEXTURE_2D, s->upload.texture);
        if (image.stride % 4) {
            for (int i = 0; i < h; ++i)
                glTexSubImage2D(GL_TEXTURE_2D, 0, 0, i, w, 1, format, GL_UNSIGNED_BYTE,
                    image.pixels + (size_t)i * image.stride);
        } else {
            glPixelStorei(GL_UNPACK_ROW_LENGTH, image.stride / 4);
            glTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, w, h, format, GL_UNSIGNED_BYTE, image.pixels);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 0);
        }
        // CPU rows start at the top. Offer the same orientation as GL pictures.
#if M7_GL_ES
        // ES 3.0 has no core BGRA upload. Swizzle the upload texture and use
        // a shader copy to retain RGBA when a plugin reads the result as an FBO.
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_R,
                        image.format == M7_SOURCE_BGRA8 ? GL_BLUE : GL_RED);
        glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_SWIZZLE_B,
                        image.format == M7_SOURCE_BGRA8 ? GL_RED : GL_BLUE);
#endif
#if M7_GL_ES || defined(M7_GL21)
        glBindFramebuffer(M7_DRAW_FBO, slot->fbo);
        glViewport(0, 0, w, h);
        blit(s, s->upload.texture, (float[4]){0, 1, 1, -1});
#else
        glBindFramebuffer(M7_READ_FBO, s->upload.fbo);
        glBindFramebuffer(M7_DRAW_FBO, slot->fbo);
        glBlitFramebuffer(0, 0, w, h, 0, h, w, 0, GL_COLOR_BUFFER_BIT, GL_NEAREST);
#endif
        strcpy(slot->owner, in->name);
        slot->id = image.id;
    }
    out->view = out->texture = handle(slot->texture);
    return 1;
}

static uint64_t clock_us(void) {
    uint64_t ticks = SDL_GetPerformanceCounter(), hz = SDL_GetPerformanceFrequency();
    return ticks / hz * 1000000 + ticks % hz * 1000000 / hz;
}

#if M7_GL_TIMERS
// Time one callback at a time. Never wait for a GPU measurement or keep a
// borrowed name pointer after the plugin unloads.
static void poll_gpu(Stage *s, DrawInputs *in) {
    if (!s->measured[0]) return;
    GLint ready;
    glGetQueryObjectiv(s->timestamps[1], GL_QUERY_RESULT_AVAILABLE, &ready);
    if (!ready) return;
    GLuint64 begin, end;
    glGetQueryObjectui64v(s->timestamps[0], GL_QUERY_RESULT, &begin);
    glGetQueryObjectui64v(s->timestamps[1], GL_QUERY_RESULT, &end);
    uint64_t us = end > begin ? (end - begin + 999) / 1000 : 0;
    if (in->effect.id && !strcmp(s->measured, in->effect.id)) in->effect.gpu_us = us;
    for (unsigned i = 0; i < in->layers; ++i)
        if (!strcmp(s->measured, in->layer[i].id)) in->layer[i].gpu_us = us;
    s->measured[0] = 0;
}

static int start_gpu(Stage *s, unsigned turn, const char *name) {
    if (!s->timestamps[0] || s->measured[0] || turn != s->turn || strlen(name) >= sizeof(s->measured))
        return 0;
    strcpy(s->measured, name);
    glQueryCounter(s->timestamps[0], GL_TIMESTAMP);
    return 1;
}

static void stop_gpu(Stage *s, int measure) {
    if (measure) glQueryCounter(s->timestamps[1], GL_TIMESTAMP);
}
#else
static void poll_gpu(Stage *s, DrawInputs *in) { (void)s; (void)in; }
static int start_gpu(Stage *s, unsigned turn, const char *name) {
    (void)s; (void)turn; (void)name;
    return 0;
}
static void stop_gpu(Stage *s, int measure) { (void)s; (void)measure; }
#endif

static int level(const Layer *l) {
    uint32_t f = l->state.flags;
    return f & M7_LAYER_CURSOR ? 3 : f & (M7_LAYER_POINTER | M7_LAYER_FOCUS) ? 2 : f & M7_LAYER_BACK ? 0 : 1;
}

static int below(const Layer *a, const Layer *b) {
    if (level(a) != level(b)) return level(a) < level(b);
    if (a->raised != b->raised) return a->raised < b->raised;
    return strcmp(a->input->id, b->input->id) < 0;
}

static int layer(Stage *s, Layer *slot, LayerInput *in, M7DrawFrameV1 *frame, unsigned turn) {
    if (strlen(in->id) >= sizeof(slot->surface.owner)) { in->result = -1; return 0; }
    if (strcmp(slot->surface.owner, in->id) || slot->surface.w != s->width || slot->surface.h != s->height) {
        release(&slot->surface);
        slot->state = (M7LayerV1){.size = sizeof(slot->state)};
    }
    frame->fresh = !slot->surface.texture;
    Image *surface = frame->fresh ? &s->spare : &slot->surface;
    if (!ensure(surface, s->width, s->height)) return 0;
    frame->target = handle(surface->fbo);
    bind_target(s, surface->fbo);
    if (frame->fresh) glClear(GL_COLOR_BUFFER_BIT);
    int measure = start_gpu(s, turn, in->id);
    uint64_t start = clock_us();
    in->result = in->run(in->context, frame, &slot->state);
    in->cpu_us = clock_us() - start;
    stop_gpu(s, measure);
    bind_target(s, 0);
    slot->state.size = sizeof(slot->state);
    float *area = slot->state.area;
    for (int j = 0; j < 4; j++) if (!isfinite(area[j])) in->result = -1;
    for (int j = 0; j < 2; j++) {
        float end = fminf(area[j] + area[j + 2], 1.f);
        area[j] = fmaxf(area[j], 0.f);
        area[j + 2] = end - area[j];
    }
    if ((in->result != 1 && in->result != 0) || area[2] <= 0 || area[3] <= 0 ||
        (frame->fresh && !in->result)) {
        release(&slot->surface);
        return 0;
    }
    if (frame->fresh) {
        slot->surface = s->spare;
        s->spare = (Image){0};
        strcpy(slot->surface.owner, in->id);
    }
    slot->input = in; // for the final composite only
    if (frame->fresh || in->raise) slot->raised = s->tick;
    return 1;
}

static Image *capture(Stage *s, GLuint back, uint64_t id) {
    Image *image = &s->picture;
    if (!ensure(image, s->width, s->height)) return NULL;
    glBindFramebuffer(M7_READ_FBO, back);
#if M7_GL_ES
    // An RGB default framebuffer cannot be copied into an RGBA texture
    // with CopyTexSubImage2D on ES. Blit to the texture's FBO instead.
    glBindFramebuffer(M7_DRAW_FBO, image->fbo);
    glBlitFramebuffer(0, 0, s->width, s->height, 0, 0, s->width, s->height,
                      GL_COLOR_BUFFER_BIT, GL_NEAREST);
#else
    glBindTexture(GL_TEXTURE_2D, image->texture);
    glCopyTexSubImage2D(GL_TEXTURE_2D, 0, 0, 0, 0, 0, s->width, s->height);
#endif
    image->id = id;
    return image;
}

static void place(Stage *s, GLuint back, Image *image, DrawInputs *in) {
    const float *crop = in->view.source, *dst = in->view.destination;
    double scale = fmin((double)dst[2] / crop[2], (double)dst[3] / crop[3]);
    int w = (int)fmaxf(roundf(scale * crop[2] * s->width), 1);
    int h = (int)fmaxf(roundf(scale * crop[3] * s->height), 1);
    int x = lroundf((dst[0] + dst[2] / 2) * s->width - w * .5f);
    int y = lroundf((dst[1] + dst[3] / 2) * s->height - h * .5f);
    bind_target(s, back);
    glClearColor(0, 0, 0, 1);
    glClear(GL_COLOR_BUFFER_BIT);
    glViewport(x, s->height - y - h, w, h);
    blit(s, image->texture, crop);
    in->shown = in->view;
    float actual[4] = {(float)x/s->width, (float)y/s->height, (float)w/s->width, (float)h/s->height};
    memcpy(in->shown.destination, actual, sizeof(actual));
}

int m7_gl_draw(void *stage, DrawInputs *in, const M7FrameMeta *meta,
               uint64_t id, uint64_t now, uint64_t target) {
    Stage *s = stage;
    int w, h;
    if (!s || !in || !meta || in->layers > M7_MAX_DRAWS || in->sources > M7_MAX_SOURCES ||
        !SDL_FlushRenderer(s->renderer) || SDL_GL_GetCurrentContext() != s->context ||
        !SDL_GetCurrentRenderOutputSize(s->renderer, &w, &h)) return 0;
    if (w <= 0 || h <= 0) return 1;
    if (!in->effect.run && !in->layers && !in->moves) {
        // A failed layer may have left a stale hit target in the input mapper.
        in->ran = 1;
        return 1;
    }
    if (w != s->width || h != s->height) {
        m7_gl_reset(s);
        s->width = w;
        s->height = h;
    }
    State saved;
    save(&saved);
    s->tick++;
    in->ran = 1;
    poll_gpu(s, in);
    const M7ViewportV1 whole = {{0,0,1,1}, {0,0,1,1}};
    in->shown = whole;
    M7ImageV1 images[2 + M7_MAX_SOURCES], extra[M7_MAX_SOURCES];
    M7DrawFrameV1 frame = {.size = sizeof(frame), .epoch = s->epoch, .id = id, .frame = meta,
        .target_us = target, .now_us = now, .width = w, .height = h, .colour = M7_COLOUR_SRGB,
        .picture = whole, .context = s->context, .images = images, .image_size = sizeof(*images)};
    uint32_t n = 0;
    bind_target(s, saved.draw);
    for (uint32_t i = 0; i < in->sources; ++i) {
        SourceInput *p = &in->source[i];
        p->result = source(s, &s->sources[i], p, now, &extra[n]);
        if (p->result == 1) ++n;
        bind_target(s, saved.draw);
    }
    for (uint32_t i = in->sources; i < M7_MAX_SOURCES; i++)
        if (s->sources[i].texture) release(&s->sources[i]);

    Image *current = NULL;
    EffectInput *e = &in->effect;
    if (e->run && (current = capture(s, saved.draw, id)) && ensure(&s->effect, w, h)) {
        int previous = e->flags & M7_DRAW_PREVIOUS;
        images[0] = picture(current, whole.destination, M7_IMAGE_PICTURE);
        unsigned count = 1;
        if (previous && s->history.texture)
            images[count++] = picture(&s->history, whole.destination, M7_IMAGE_PREVIOUS);
        memcpy(images + count, extra, n * sizeof(*extra));
        frame.image_count = count + n;
        frame.target = handle(s->effect.fbo);
        bind_target(s, s->effect.fbo);
        int measure = start_gpu(s, 0, e->id);
        uint64_t start = clock_us();
        e->result = e->run(e->context, &frame);
        e->cpu_us = clock_us() - start;
        stop_gpu(s, measure);
        bind_target(s, saved.draw);
        if (previous && !m7_generated(meta)) {
            Image prior = s->history;
            s->history = s->picture;
            s->picture = prior;
            current = &s->history;
        }
        if (e->result == 1) {
            current = &s->effect;
            current->id = id;
            if (!in->moves) blit(s, current->texture, whole.source);
        }
    }
    if (in->moves && (current || (current = capture(s, saved.draw, id)))) {
        place(s, saved.draw, current, in);
        frame.picture = in->shown;
        current = NULL;
    }
    Layer *order[M7_MAX_DRAWS];
    unsigned visible = 0, turn = e->run != NULL;
    for (uint32_t i = 0; i < in->layers; ++i) {
        LayerInput *p = &in->layer[i];
        Layer *slot = &s->layers[i];
        p->shown = p->order = 0;
        unsigned count = 0;
        if (p->flags & M7_DRAW_PICTURE) {
            if (!current) current = capture(s, saved.draw, id);
            if (current) images[count++] = picture(current, frame.picture.destination, M7_IMAGE_PICTURE);
        }
        memcpy(images + count, extra, n * sizeof(*extra));
        frame.image_count = count + n;
        if (!layer(s, slot, p, &frame, turn++)) continue;
        unsigned pos = visible++;
        while (pos && below(slot, order[pos - 1])) {
            order[pos] = order[pos - 1];
            pos--;
        }
        order[pos] = slot;
    }
    for (uint32_t i = in->layers; i < M7_MAX_DRAWS; ++i)
        if (s->layers[i].surface.texture) release(&s->layers[i].surface);
    bind_target(s, saved.draw);
    glEnable(GL_BLEND);
    glBlendFunc(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
    glEnable(GL_SCISSOR_TEST);
    for (unsigned i = 0; i < visible; ++i) {
        Layer *l = order[i];
        const float *a = l->state.area;
        int x = floorf(a[0]*w), y = floorf(a[1]*h);
        int right = ceilf((a[0]+a[2])*w), bottom = ceilf((a[1]+a[3])*h);
        glScissor(x, h-bottom, right-x, bottom-y);
        blit(s, l->surface.texture, whole.source);
        l->input->order = i;
        l->input->shown = l->state.flags;
        memcpy(l->input->area, a, sizeof(l->input->area));
        l->input = NULL;
    }
    s->turn = turn ? (s->turn + 1) % turn : 0;
    restore(&saved);
    return 1;
}

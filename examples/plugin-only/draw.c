// A small existing SDL renderer. Only open, draw and close touch the adapter.
#include "plugin_draw.h"
#include <SDL.h>
#include <stdio.h>
#if defined(M7_GLES)
#include <GLES3/gl3.h>
#elif defined(__APPLE__)
#define GL_SILENCE_DEPRECATION
#include <OpenGL/gl.h>
#else
#include <GL/gl.h>
#endif

enum { INPUT_W = 1280, INPUT_H = 720, WIDTH = 160, HEIGHT = 90 };

int draw(M7PluginManager *manager, const M7OpenV1 *video, void *view) {
    static uint8_t yuv[INPUT_W * INPUT_H * 3 / 2], rgba[WIDTH * HEIGHT * 4];
    if (video->width != INPUT_W || video->height != INPUT_H) return 1;
    if (SDL_Init(SDL_INIT_VIDEO)) { fprintf(stderr, "%s\n", SDL_GetError()); return 1; }
#if defined(M7_GLES)
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_PROFILE_MASK, SDL_GL_CONTEXT_PROFILE_ES);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MAJOR_VERSION, 3);
    SDL_GL_SetAttribute(SDL_GL_CONTEXT_MINOR_VERSION, 0);
#endif
    SDL_Window *window = SDL_CreateWindow("Plugin check", 0, 0, WIDTH, HEIGHT,
                                          SDL_WINDOW_OPENGL | SDL_WINDOW_HIDDEN);
    SDL_Renderer *renderer = window ? SDL_CreateRenderer(window, -1, SDL_RENDERER_ACCELERATED) : NULL;
    SDL_Texture *texture = renderer ? SDL_CreateTexture(renderer, SDL_PIXELFORMAT_IYUV,
                                                        SDL_TEXTUREACCESS_STREAMING,
                                                        INPUT_W, INPUT_H) : NULL;
    int width = 0, height = 0, status = 1;
    uint32_t sequence = 0;
    M7PluginDraw *stage = NULL;
    if (!texture || SDL_GetRendererOutputSize(renderer, &width, &height) ||
        width != WIDTH || height != HEIGHT) goto done;
    stage = m7_draw_open_for(manager, video, renderer, view);
    if (!stage) goto done;

    for (;;) {
        size_t n = fread(yuv, 1, sizeof(yuv), stdin);
        if (!n && feof(stdin) && !ferror(stdin)) break;
        if (n != sizeof(yuv)) goto done;
        SDL_PumpEvents();
        const uint8_t *u = yuv + INPUT_W * INPUT_H;
        const uint8_t *v = u + INPUT_W * INPUT_H / 4;
        if (SDL_UpdateYUVTexture(texture, NULL, yuv, INPUT_W, u, INPUT_W / 2, v, INPUT_W / 2) ||
            SDL_RenderClear(renderer) || SDL_RenderCopy(renderer, texture, NULL, NULL)) goto done;

        M7FrameMeta meta = {.tags = {++sequence}};
        if (m7_draw_sdl(stage, &meta, sequence, SDL_GetTicks64() * 1000, 0) < 0) goto done;

        // Readback is only for the pixel check. The app still owns every swap.
        if (SDL_RenderFlush(renderer)) goto done;
        glReadPixels(0, 0, WIDTH, HEIGHT, GL_RGBA, GL_UNSIGNED_BYTE, rgba);
        if (glGetError() != GL_NO_ERROR ||
            fwrite(rgba, 1, sizeof(rgba), stdout) != sizeof(rgba)) goto done;
        SDL_RenderPresent(renderer);
    }
    status = 0;
done:
    if (status) fprintf(stderr, "SDL drawing failed at frame %u: %s\n", sequence, SDL_GetError());
    if (stage) m7_draw_close(stage);
    if (texture) SDL_DestroyTexture(texture);
    if (renderer) SDL_DestroyRenderer(renderer);
    if (window) SDL_DestroyWindow(window);
    SDL_Quit();
    return status;
}

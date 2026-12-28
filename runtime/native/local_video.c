// The local SDK lends a size-sealed, private XR24 image. No device
// descriptors or screen capture permissions enter the viewer.
#define _GNU_SOURCE
#include <SDL3/SDL.h>
#include <fcntl.h>
#include <libswscale/swscale.h>
#include <sys/mman.h>
#include <unistd.h>

// I420 is the ordinary eight-bit SDL filter input. Keep its exact plane layout.
int ml_local_read(int fd, int w, int h, int pitch, uint8_t *dst, size_t size) {
    size_t length = (size_t)pitch * h;
    if (w <= 0 || h <= 0 || w % 2 || h % 2 || pitch < 4*w ||
        size != (size_t)w*h*3/2 || lseek(fd, 0, SEEK_END) < (off_t)length)
        return -1;
    int seals = fcntl(fd, F_GET_SEALS);
    if (seals < 0 || (seals & (F_SEAL_GROW | F_SEAL_SHRINK)) != (F_SEAL_GROW | F_SEAL_SHRINK))
        return -1;
    uint8_t *src = mmap(NULL, length, PROT_READ, MAP_SHARED, fd, 0);
    if (src == MAP_FAILED) return -1;
    int ok = 0;
    struct SwsContext *ctx = sws_getContext(w,h,AV_PIX_FMT_BGR0,w,h,AV_PIX_FMT_YUV420P,
                                            SWS_FAST_BILINEAR,NULL,NULL,NULL);
    if (ctx) {
        const uint8_t *planes[] = {src, NULL, NULL, NULL};
        int strides[] = {pitch,0,0,0};
        uint8_t *out[] = {dst, dst+w*h, dst+w*h+w*h/4, NULL};
        int rows[] = {w,w/2,w/2,0};
        ok = sws_scale(ctx, planes, strides, 0, h, out, rows) == h;
        sws_freeContext(ctx);
    }
    munmap(src, length);
    return ok ? 0 : -1;
}

// Read the composed render target after plugin/HUD draw calls and before swap.
int ml_local_finish(int fd, int w, int h, int pitch, SDL_Renderer *renderer) {
    int rw, rh;
    if (!SDL_GetCurrentRenderOutputSize(renderer, &rw, &rh) || rw <= 0 || rh <= 0 ||
        rw > 8192 || rh > 8192) return -1;
    size_t length = (size_t)pitch*h;
    void *pixels = mmap(NULL, length, PROT_READ|PROT_WRITE, MAP_SHARED, fd, 0);
    if (pixels == MAP_FAILED) return -1;
    int rc = -1;
    SDL_Surface *target = SDL_CreateSurfaceFrom(w, h, SDL_PIXELFORMAT_XRGB8888, pixels, pitch);
    SDL_Surface *source = SDL_RenderReadPixels(renderer, NULL);
    // The renderer picks the format, which can carry an alpha channel.
    if (source && target && SDL_SetSurfaceBlendMode(source, SDL_BLENDMODE_NONE) &&
        SDL_BlitSurfaceScaled(source, NULL, target, NULL, SDL_SCALEMODE_NEAREST))
        rc = 0;
    SDL_DestroySurface(source);
    SDL_DestroySurface(target);
    munmap(pixels,length);
    return rc;
}

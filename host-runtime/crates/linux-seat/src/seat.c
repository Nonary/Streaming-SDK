#define _GNU_SOURCE
// Only connects to the authenticated X server inside this worker's namespace.
#include <xcb/xcb.h>
#include <xcb/xtest.h>
#include <poll.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <gbm.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <linux/dma-buf.h>
#include <sys/ioctl.h>

struct display {
    xcb_connection_t *conn;
    xcb_screen_t *screen;
    struct gbm_device *gpu;
    EGLDisplay egl;
    EGLContext context;
    int fd;
};

void seat_close(struct display *d) {
    if (d->context) eglDestroyContext(d->egl, d->context);
    if (d->egl) eglTerminate(d->egl);
    if (d->gpu) gbm_device_destroy(d->gpu);
    if (d->fd >= 0) close(d->fd);
    if (d->conn) xcb_disconnect(d->conn);
    free(d);
}

struct display *seat_open(uint32_t width, uint32_t height, const char *node) {
    struct display *d = calloc(1, sizeof(*d));
    if (!d) return NULL;
    d->fd = -1;
    d->conn = xcb_connect(NULL, NULL);
    if (xcb_connection_has_error(d->conn)) goto failed;
    d->screen = xcb_setup_roots_iterator(xcb_get_setup(d->conn)).data;
    if (!d->screen || d->screen->root_depth != 24 ||
        d->screen->width_in_pixels != width || d->screen->height_in_pixels != height) goto failed;
    if (node) {
        d->fd = open(node, O_RDWR | O_CLOEXEC);
        if (d->fd < 0 || !(d->gpu = gbm_create_device(d->fd))) goto failed;
    } else {
        const xcb_query_extension_reply_t *test = xcb_get_extension_data(d->conn, &xcb_test_id);
        if (!test || !test->present) goto failed;
    }
    return d;
failed:
    seat_close(d);
    return NULL;
}

int seat_event(struct display *d, uint8_t type, uint8_t detail, int16_t dx, int16_t dy) {
    xcb_generic_error_t *err = xcb_request_check(d->conn,
        xcb_test_fake_input_checked(d->conn, type, detail, 0, XCB_NONE, dx, dy, 0));
    if (err) { free(err); return 0; }
    return !xcb_connection_has_error(d->conn);
}

static int read_texture(struct display *d, int fd, uint32_t pitch, uint32_t offset,
                        uint64_t modifier, uint32_t format, uint8_t *dst) {
    if (!d->context) {
        d->egl = eglGetPlatformDisplay(EGL_PLATFORM_GBM_KHR, d->gpu, NULL);
        EGLConfig config;
        EGLint count;
        const EGLint cfg[] = {EGL_SURFACE_TYPE, EGL_DONT_CARE, EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE};
        const EGLint ctx[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
        if (!d->egl || !eglInitialize(d->egl, NULL, NULL) || !eglBindAPI(EGL_OPENGL_ES_API) ||
            !eglChooseConfig(d->egl, cfg, &config, 1, &count) || !count) return 0;
        d->context = eglCreateContext(d->egl, config, EGL_NO_CONTEXT, ctx);
        if (!d->context) return 0;
    }
    if (!eglMakeCurrent(d->egl, EGL_NO_SURFACE, EGL_NO_SURFACE, d->context)) return 0;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC bind_image =
        (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)eglGetProcAddress("glEGLImageTargetTexture2DOES");
    const int w = d->screen->width_in_pixels, h = d->screen->height_in_pixels;
    const EGLAttrib attrs[] = {
        EGL_WIDTH, w, EGL_HEIGHT, h, EGL_LINUX_DRM_FOURCC_EXT, format,
        EGL_DMA_BUF_PLANE0_FD_EXT, fd, EGL_DMA_BUF_PLANE0_PITCH_EXT, pitch,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, offset,
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT, (uint32_t)modifier,
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, modifier >> 32, EGL_NONE
    };
    EGLImage image = eglCreateImage(d->egl, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT, NULL, attrs);
    int ok = 0;
    if (image && bind_image) {
        GLuint texture, fbo;
        glGenTextures(1, &texture);
        glBindTexture(GL_TEXTURE_2D, texture);
        bind_image(GL_TEXTURE_2D, image);
        glGenFramebuffers(1, &fbo);
        glBindFramebuffer(GL_FRAMEBUFFER, fbo);
        glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);
        if (glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE) {
            // Qualification only: retain all 10 bits for the PQ probe.
            int ten = format == GBM_FORMAT_XRGB2101010 || format == GBM_FORMAT_ARGB2101010 ||
                      format == GBM_FORMAT_XBGR2101010 || format == GBM_FORMAT_ABGR2101010;
            glReadPixels(0, 0, w, h, GL_RGBA, ten ? 0x8368 /* GL_UNSIGNED_INT_2_10_10_10_REV */ : GL_UNSIGNED_BYTE, dst);
            ok = glGetError() == GL_NO_ERROR;
            if (ok && !ten) {
                for (int i = 0; i < w * h * 4; i += 4) {
                    uint8_t r = dst[i];
                    dst[i] = dst[i + 2];
                    dst[i + 2] = r;
                }
            }
        }
        glDeleteFramebuffers(1, &fbo);
        glDeleteTextures(1, &texture);
    }
    if (image) eglDestroyImage(d->egl, image);
    eglMakeCurrent(d->egl, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
    return ok;
}

// Only the optional local CPU editor needs a private writable copy. Never
// map the leased scanout for writing or lend it to an editor.
int seat_read(struct display *d, int fd, int fence, uint32_t pitch, uint32_t offset,
              uint64_t modifier, uint32_t format, uint8_t *dst) {
    if (!d->gpu) return 0;
    if (fence >= 0) {
        struct pollfd p = { .fd = fence, .events = POLLIN };
        if (poll(&p, 1, 100) != 1 || p.revents != POLLIN) return 0;
    }
    uint32_t w = d->screen->width_in_pixels, h = d->screen->height_in_pixels;
    if (modifier != 0 || (format != GBM_FORMAT_XRGB8888 && format != GBM_FORMAT_ARGB8888))
        return read_texture(d, fd, pitch, offset, modifier, format, dst);
    struct gbm_import_fd_modifier_data info = {
        .width = w, .height = h, .format = format, .num_fds = 1,
        .fds = {fd}, .strides = {pitch}, .offsets = {offset}, .modifier = modifier
    };
    struct gbm_bo *bo = gbm_bo_import(d->gpu, GBM_BO_IMPORT_FD_MODIFIER, &info, 0);
    if (!bo) return 0;
    void *token;
    uint32_t stride;
    uint8_t *src = gbm_bo_map(bo, 0, 0, w, h, GBM_BO_TRANSFER_READ, &stride, &token);
    int ok = 0;
    if (src && src != (void *)-1) {
        if (stride >= w * 4) {
            for (uint32_t y = 0; y < h; y++)
                memcpy(dst + (size_t)y * w * 4, src + (size_t)y * stride, w * 4);
            ok = 1;
        }
        gbm_bo_unmap(bo, token);
    }
    gbm_bo_destroy(bo);
    return ok;
}

int seat_frame(struct display *d, const uint8_t *src, uint32_t *pitch, uint64_t *modifier, int *fence) {
    int w = d->screen->width_in_pixels, h = d->screen->height_in_pixels;
    int fd = -1;
    struct gbm_bo *bo = NULL;
    bo = gbm_bo_create(d->gpu, w, h, GBM_FORMAT_XRGB8888, GBM_BO_USE_LINEAR | GBM_BO_USE_SCANOUT);
    if (!bo || gbm_bo_get_plane_count(bo) != 1 || gbm_bo_get_offset(bo, 0)) goto done;
    uint32_t stride;
    void *token;
    uint8_t *pixels = gbm_bo_map(bo, 0, 0, w, h, GBM_BO_TRANSFER_WRITE, &stride, &token);
    if (!pixels || pixels == (void *)-1) goto done;
    if (stride >= (uint32_t)w * 4) {
        for (int y = 0; y < h; y++)
            memcpy(pixels + (size_t)y * stride, src + y * w * 4, w * 4);
    }
    gbm_bo_unmap(bo, token);
    if (stride < (uint32_t)w * 4) goto done;
    *pitch = gbm_bo_get_stride(bo);
    *modifier = gbm_bo_get_modifier(bo);
    fd = gbm_bo_get_fd(bo);
    if (fd >= 0) {
        struct dma_buf_export_sync_file sync = { .flags = DMA_BUF_SYNC_READ, .fd = -1 };
        if (ioctl(fd, DMA_BUF_IOCTL_EXPORT_SYNC_FILE, &sync) < 0) {
            close(fd);
            fd = -1;
        } else *fence = sync.fd;
    }
done:
    if (bo) gbm_bo_destroy(bo);
    return fd;
}

// Observe the private desktop for the diagnostic without changing input state.
int seat_position(struct display *d) {
    xcb_query_pointer_reply_t *reply = xcb_query_pointer_reply(
        d->conn, xcb_query_pointer(d->conn, d->screen->root), NULL);
    if (!reply) return -1;
    int x = reply->root_x;
    free(reply);
    return x;
}

#include <sys/socket.h>
// The parent lives outside this PID namespace, so Linux reports PID zero.
int seat_channel(void) {
    struct ucred cred;
    socklen_t len = sizeof(cred);
    return getsockopt(0, SOL_SOCKET, SO_PEERCRED, &cred, &len) == 0 &&
        len == sizeof(cred) && cred.uid == getuid() && cred.pid == 0;
}

// The optional title probe must see a mapped application window. Search
// through the window manager's frames without trusting a title or class.
static int visible(struct display *d, xcb_window_t parent, xcb_atom_t pid_atom,
                   uint32_t pid, int depth) {
    xcb_query_tree_reply_t *tree = xcb_query_tree_reply(
        d->conn, xcb_query_tree(d->conn, parent), NULL);
    if (!tree) return 0;
    const xcb_window_t *children = xcb_query_tree_children(tree);
    int found = 0;
    for (int i = 0; !found && i < tree->children_len; ++i) {
        xcb_window_t w = children[i];
        xcb_get_window_attributes_reply_t *attr = xcb_get_window_attributes_reply(
            d->conn, xcb_get_window_attributes(d->conn, w), NULL);
        if (!attr) continue;
        int mapped = attr->map_state == XCB_MAP_STATE_VIEWABLE;
        free(attr);
        if (!mapped) continue;
        xcb_get_property_reply_t *p = xcb_get_property_reply(d->conn,
            xcb_get_property(d->conn, 0, w, pid_atom, XCB_ATOM_CARDINAL, 0, 1), NULL);
        if (p && p->format == 32 && xcb_get_property_value_length(p) == 4 &&
            *(const uint32_t*)xcb_get_property_value(p) == pid) {
            xcb_get_geometry_reply_t *g = xcb_get_geometry_reply(
                d->conn, xcb_get_geometry(d->conn, w), NULL);
            found = g && g->width >= 160 && g->height >= 120;
            free(g);
        }
        free(p);
        if (!found && depth > 0)
            found = visible(d, w, pid_atom, pid, depth - 1);
    }
    free(tree);
    return found;
}

int seat_window(struct display *d, uint32_t pid) {
    const char name[] = "_NET_WM_PID";
    xcb_intern_atom_reply_t *atom = xcb_intern_atom_reply(d->conn,
        xcb_intern_atom(d->conn, 1, sizeof(name) - 1, name), NULL);
    if (!atom) return 0;
    int result = atom->atom && visible(d, d->screen->root, atom->atom, pid, 2);
    free(atom);
    return result;
}

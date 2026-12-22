#define _GNU_SOURCE
#include "snapshot_native.h"

#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>
#include <drm_fourcc.h>
#include <fcntl.h>
#include <gbm.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <xf86drm.h>

struct image_texture {
    EGLImageKHR image;
    GLuint texture;
};

struct copy_job {
    struct image_texture source, target;
    struct gbm_bo *buffer;
    GLuint framebuffer;
    EGLSyncKHR completion;
    bool submitted;
};

struct vibe_snapshot {
    int render_fd;
    struct gbm_device *gbm;
    EGLDisplay display;
    EGLContext context;
    EGLSurface surface;
    bool initialized, modifiers;
    PFNEGLCREATEIMAGEKHRPROC create_image;
    PFNEGLDESTROYIMAGEKHRPROC destroy_image;
    PFNGLEGLIMAGETARGETTEXTURE2DOESPROC bind_image;
    PFNEGLCREATESYNCKHRPROC create_sync;
    PFNEGLDESTROYSYNCKHRPROC destroy_sync;
    PFNEGLWAITSYNCKHRPROC wait_sync;
    PFNEGLCLIENTWAITSYNCKHRPROC client_wait_sync;
    PFNEGLDUPNATIVEFENCEFDANDROIDPROC export_sync;
    GLuint program;
    GLint position, sampler;
    struct copy_job job;
    uint32_t width, height, fourcc;
    struct vibe_snapshot_output prepared;
};

static bool has_extension(const char *extensions, const char *name) {
    if (!extensions) return false;
    size_t length = strlen(name);
    for (const char *match = extensions; (match = strstr(match, name)); match += length) {
        if ((match == extensions || match[-1] == ' ') &&
            (match[length] == '\0' || match[length] == ' ')) return true;
    }
    return false;
}

static GLuint compile_shader(GLenum kind, const char *text) {
    GLuint shader = glCreateShader(kind);
    if (!shader) return 0;
    glShaderSource(shader, 1, &text, NULL);
    glCompileShader(shader);
    GLint compiled;
    glGetShaderiv(shader, GL_COMPILE_STATUS, &compiled);
    if (compiled == GL_TRUE) return shader;
    glDeleteShader(shader);
    return 0;
}

static bool make_program(struct vibe_snapshot *snapshot) {
    static const char vertex[] =
        "attribute vec2 position; varying highp vec2 coordinates;"
        "void main() { gl_Position = vec4(position, 0.0, 1.0);"
        "coordinates = position * 0.5 + 0.5; }";
    static const char fragment[] =
        "#extension GL_OES_EGL_image_external : require\n"
        "precision highp float; varying highp vec2 coordinates;"
        "uniform highp samplerExternalOES source_texture;"
        "void main() { gl_FragColor = texture2D(source_texture, coordinates); }";
    GLuint vs = compile_shader(GL_VERTEX_SHADER, vertex);
    GLuint fs = compile_shader(GL_FRAGMENT_SHADER, fragment);
    if (vs && fs) {
        snapshot->program = glCreateProgram();
        if (snapshot->program) {
            glAttachShader(snapshot->program, vs);
            glAttachShader(snapshot->program, fs);
            glLinkProgram(snapshot->program);
        }
    }
    if (vs) glDeleteShader(vs);
    if (fs) glDeleteShader(fs);
    if (!snapshot->program) return false;
    GLint linked;
    glGetProgramiv(snapshot->program, GL_LINK_STATUS, &linked);
    if (linked != GL_TRUE) return false;
    snapshot->position = glGetAttribLocation(snapshot->program, "position");
    snapshot->sampler = glGetUniformLocation(snapshot->program, "source_texture");
    return snapshot->position >= 0 && snapshot->sampler >= 0;
}

static bool make_current(const struct vibe_snapshot *snapshot) {
    return eglMakeCurrent(snapshot->display, snapshot->surface, snapshot->surface,
                          snapshot->context) == EGL_TRUE;
}

static bool initialize(struct vibe_snapshot *snapshot) {
    PFNEGLGETPLATFORMDISPLAYEXTPROC get_display =
        (PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
    if (!get_display) return false;
    snapshot->display = get_display(EGL_PLATFORM_GBM_KHR, snapshot->gbm, NULL);
    if (snapshot->display == EGL_NO_DISPLAY ||
        eglInitialize(snapshot->display, NULL, NULL) != EGL_TRUE) return false;
    snapshot->initialized = true;
    if (eglBindAPI(EGL_OPENGL_ES_API) != EGL_TRUE) return false;

    const char *extensions = eglQueryString(snapshot->display, EGL_EXTENSIONS);
    if (!has_extension(extensions, "EGL_EXT_image_dma_buf_import") ||
        !has_extension(extensions, "EGL_KHR_fence_sync") ||
        !has_extension(extensions, "EGL_ANDROID_native_fence_sync") ||
        !has_extension(extensions, "EGL_KHR_wait_sync")) return false;
    snapshot->modifiers = has_extension(extensions, "EGL_EXT_image_dma_buf_import_modifiers");
    snapshot->create_image = (PFNEGLCREATEIMAGEKHRPROC)eglGetProcAddress("eglCreateImageKHR");
    snapshot->destroy_image = (PFNEGLDESTROYIMAGEKHRPROC)eglGetProcAddress("eglDestroyImageKHR");
    snapshot->bind_image = (PFNGLEGLIMAGETARGETTEXTURE2DOESPROC)
        eglGetProcAddress("glEGLImageTargetTexture2DOES");
    snapshot->create_sync = (PFNEGLCREATESYNCKHRPROC)eglGetProcAddress("eglCreateSyncKHR");
    snapshot->destroy_sync = (PFNEGLDESTROYSYNCKHRPROC)eglGetProcAddress("eglDestroySyncKHR");
    snapshot->wait_sync = (PFNEGLWAITSYNCKHRPROC)eglGetProcAddress("eglWaitSyncKHR");
    snapshot->client_wait_sync = (PFNEGLCLIENTWAITSYNCKHRPROC)eglGetProcAddress("eglClientWaitSyncKHR");
    snapshot->export_sync = (PFNEGLDUPNATIVEFENCEFDANDROIDPROC)
        eglGetProcAddress("eglDupNativeFenceFDANDROID");
    if (!snapshot->create_image || !snapshot->destroy_image || !snapshot->bind_image ||
        !snapshot->create_sync || !snapshot->destroy_sync || !snapshot->wait_sync ||
        !snapshot->client_wait_sync || !snapshot->export_sync) return false;

    bool surfaceless = has_extension(extensions, "EGL_KHR_surfaceless_context");
    const EGLint config_attrs[] = {
        EGL_SURFACE_TYPE, surfaceless ? EGL_DONT_CARE : EGL_PBUFFER_BIT,
        EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE,
    };
    EGLConfig config;
    EGLint count;
    if (eglChooseConfig(snapshot->display, config_attrs, &config, 1, &count) != EGL_TRUE || count < 1)
        return false;
    if (!surfaceless) {
        const EGLint surface[] = {EGL_WIDTH, 1, EGL_HEIGHT, 1, EGL_NONE};
        snapshot->surface = eglCreatePbufferSurface(snapshot->display, config, surface);
        if (snapshot->surface == EGL_NO_SURFACE) return false;
    }
    const EGLint context[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
    snapshot->context = eglCreateContext(snapshot->display, config, EGL_NO_CONTEXT, context);
    if (snapshot->context == EGL_NO_CONTEXT || !make_current(snapshot)) return false;
    const char *gl_extensions = (const char *)glGetString(GL_EXTENSIONS);
    return has_extension(gl_extensions, "GL_OES_EGL_image") &&
           has_extension(gl_extensions, "GL_OES_EGL_image_external") && make_program(snapshot);
}

struct vibe_snapshot *vibe_snapshot_create(int render_fd) {
    struct vibe_snapshot *snapshot = calloc(1, sizeof(*snapshot));
    if (!snapshot) return NULL;
    snapshot->prepared.fd = -1;
    snapshot->render_fd = fcntl(render_fd, F_DUPFD_CLOEXEC, 0);
    if (snapshot->render_fd >= 0) snapshot->gbm = gbm_create_device(snapshot->render_fd);
    if (snapshot->gbm && initialize(snapshot)) return snapshot;
    vibe_snapshot_destroy(snapshot);
    return NULL;
}

static int rgb_precision(uint32_t fourcc) {
    switch (fourcc) {
    case DRM_FORMAT_XRGB8888:
    case DRM_FORMAT_ARGB8888:
    case DRM_FORMAT_XBGR8888:
    case DRM_FORMAT_ABGR8888:
        return 8;
    case DRM_FORMAT_XRGB2101010:
    case DRM_FORMAT_ARGB2101010:
    case DRM_FORMAT_XBGR2101010:
    case DRM_FORMAT_ABGR2101010:
        return 10;
    default:
        return 0;
    }
}

/* Alternate channel order at the same precision and alpha semantics. */
static uint32_t swap_rgb(uint32_t fourcc) {
    switch (fourcc) {
    case DRM_FORMAT_XRGB8888: return DRM_FORMAT_XBGR8888;
    case DRM_FORMAT_ARGB8888: return DRM_FORMAT_ABGR8888;
    case DRM_FORMAT_XBGR8888: return DRM_FORMAT_XRGB8888;
    case DRM_FORMAT_ABGR8888: return DRM_FORMAT_ARGB8888;
    case DRM_FORMAT_XRGB2101010: return DRM_FORMAT_XBGR2101010;
    case DRM_FORMAT_ARGB2101010: return DRM_FORMAT_ABGR2101010;
    case DRM_FORMAT_XBGR2101010: return DRM_FORMAT_XRGB2101010;
    case DRM_FORMAT_ABGR2101010: return DRM_FORMAT_ARGB2101010;
    default: return fourcc;
    }
}

static EGLImageKHR import_plane(const struct vibe_snapshot *snapshot, uint32_t width, uint32_t height,
                                uint32_t fourcc, int fd, uint32_t pitch, uint32_t offset,
                                uint64_t modifier) {
    if (width > INT32_MAX || height > INT32_MAX || pitch > INT32_MAX || offset > INT32_MAX ||
        (!snapshot->modifiers && modifier != DRM_FORMAT_MOD_LINEAR &&
         modifier != DRM_FORMAT_MOD_INVALID)) return EGL_NO_IMAGE_KHR;
    EGLint attrs[] = {
        EGL_WIDTH, (EGLint)width, EGL_HEIGHT, (EGLint)height,
        EGL_LINUX_DRM_FOURCC_EXT, (EGLint)fourcc,
        EGL_DMA_BUF_PLANE0_FD_EXT, fd,
        EGL_DMA_BUF_PLANE0_PITCH_EXT, (EGLint)pitch,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT, (EGLint)offset,
        snapshot->modifiers && modifier != DRM_FORMAT_MOD_INVALID
            ? EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT : EGL_NONE, (EGLint)(uint32_t)modifier,
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT, (EGLint)(uint32_t)(modifier >> 32), EGL_NONE,
    };
    return snapshot->create_image(snapshot->display, EGL_NO_CONTEXT, EGL_LINUX_DMA_BUF_EXT,
                                  NULL, attrs);
}

static void drop_image(const struct vibe_snapshot *snapshot, struct image_texture *image, bool current) {
    if (current && image->texture) glDeleteTextures(1, &image->texture);
    if (image->image != EGL_NO_IMAGE_KHR) snapshot->destroy_image(snapshot->display, image->image);
    *image = (struct image_texture){0};
}

static void drop_target(struct vibe_snapshot *snapshot, bool current) {
    struct copy_job *job = &snapshot->job;
    if (current && job->framebuffer) glDeleteFramebuffers(1, &job->framebuffer);
    job->framebuffer = 0;
    drop_image(snapshot, &job->target, current);
    if (job->buffer) gbm_bo_destroy(job->buffer);
    job->buffer = NULL;
}

static void drop_job(struct vibe_snapshot *snapshot, bool current) {
    struct copy_job *job = &snapshot->job;
    if (job->completion != EGL_NO_SYNC_KHR) snapshot->destroy_sync(snapshot->display, job->completion);
    drop_target(snapshot, current);
    drop_image(snapshot, &job->source, current);
    *job = (struct copy_job){0};
}

static void bind_texture(const struct vibe_snapshot *snapshot, struct image_texture *image,
                         GLenum target) {
    glGenTextures(1, &image->texture);
    glBindTexture(target, image->texture);
    glTexParameteri(target, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
    glTexParameteri(target, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
    glTexParameteri(target, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
    glTexParameteri(target, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
    snapshot->bind_image(target, image->image);
}

static bool create_target(struct vibe_snapshot *snapshot, const struct vibe_snapshot_input *input,
                          uint32_t fourcc, uint32_t usage, int precision,
                          struct vibe_snapshot_output *output) {
    struct copy_job *job = &snapshot->job;
    int fd = -1;
    job->buffer = gbm_bo_create(snapshot->gbm, input->width, input->height, fourcc, usage);
    if (!job->buffer || gbm_bo_get_plane_count(job->buffer) != 1) goto fail;
    // The first PRIME export determines the access mode of the cached DMA-BUF.
    // GBM's FD getter can export it writable, so export the handle directly.
    uint32_t handle = gbm_bo_get_handle_for_plane(job->buffer, 0).u32;
    if (!handle || drmPrimeHandleToFD(snapshot->render_fd, handle, DRM_CLOEXEC, &fd) != 0)
        goto fail;
    int flags = fcntl(fd, F_GETFL);
    if (flags < 0 || (flags & O_ACCMODE) != O_RDONLY) goto fail;
    uint32_t pitch = gbm_bo_get_stride_for_plane(job->buffer, 0);
    uint32_t offset = gbm_bo_get_offset(job->buffer, 0);
    uint64_t modifier = gbm_bo_get_modifier(job->buffer);
    if (pitch < input->width * 4) goto fail;
    job->target.image = import_plane(snapshot, input->width, input->height, fourcc,
                                     fd, pitch, offset, modifier);
    if (job->target.image == EGL_NO_IMAGE_KHR) goto fail;
    bind_texture(snapshot, &job->target, GL_TEXTURE_2D);
    glGenFramebuffers(1, &job->framebuffer);
    glBindFramebuffer(GL_FRAMEBUFFER, job->framebuffer);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D,
                           job->target.texture, 0);
    if (glCheckFramebufferStatus(GL_FRAMEBUFFER) != GL_FRAMEBUFFER_COMPLETE) goto fail;
    GLint red, green, blue;
    glGetIntegerv(GL_RED_BITS, &red);
    glGetIntegerv(GL_GREEN_BITS, &green);
    glGetIntegerv(GL_BLUE_BITS, &blue);
    if (glGetError() != GL_NO_ERROR || red != precision || green != precision || blue != precision)
        goto fail;
    output->fd = fd;
    output->fourcc = fourcc;
    output->pitch = pitch;
    output->offset = offset;
    output->modifier = modifier;
    return true;
fail:
    if (fd >= 0) close(fd);
    drop_target(snapshot, true);
    (void)glGetError();
    return false;
}

static bool prepare_target(struct vibe_snapshot *snapshot, const struct vibe_snapshot_input *input,
                           int precision, struct vibe_snapshot_output *output) {
    static const uint32_t usages[] = {
        GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
        GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT,
        GBM_BO_USE_RENDERING,
    };
    for (size_t i = 0; i < sizeof(usages) / sizeof(usages[0]); ++i) {
        if (create_target(snapshot, input, input->fourcc, usages[i], precision, output) ||
            create_target(snapshot, input, swap_rgb(input->fourcc), usages[i], precision, output))
            return true;
    }
    return false;
}

static void discard_prepared(struct vibe_snapshot *snapshot, bool current) {
    if (snapshot->prepared.fd < 0) return;
    close(snapshot->prepared.fd);
    snapshot->prepared.fd = -1;
    drop_target(snapshot, current);
}

void vibe_snapshot_prepare_next(struct vibe_snapshot *snapshot) {
    // Only the unsubmitted destination lives between requests. Never reuse
    // storage that a consumer may still hold, or keep a producer descriptor.
    if (!snapshot || !snapshot->fourcc || snapshot->job.submitted ||
        snapshot->prepared.fd >= 0 || !make_current(snapshot)) return;
    const struct vibe_snapshot_input mode = {
        .width = snapshot->width, .height = snapshot->height, .fourcc = snapshot->fourcc,
    };
    snapshot->prepared = (struct vibe_snapshot_output){.fd = -1, .fence_fd = -1};
    prepare_target(snapshot, &mode, rgb_precision(mode.fourcc), &snapshot->prepared);
}

static bool queue_source_wait(const struct vibe_snapshot *snapshot, int fd) {
    if (fd < 0) return true;
    int duplicate = fcntl(fd, F_DUPFD_CLOEXEC, 0);
    if (duplicate < 0) return false;
    const EGLint attrs[] = {EGL_SYNC_NATIVE_FENCE_FD_ANDROID, duplicate, EGL_NONE};
    /* EGL_ANDROID_native_fence_sync takes ownership of the duplicate. */
    EGLSyncKHR sync = snapshot->create_sync(snapshot->display, EGL_SYNC_NATIVE_FENCE_ANDROID, attrs);
    if (sync == EGL_NO_SYNC_KHR) return false;
    EGLint waited = snapshot->wait_sync(snapshot->display, sync, 0);
    snapshot->destroy_sync(snapshot->display, sync);
    return waited == EGL_TRUE;
}

int vibe_snapshot_copy(struct vibe_snapshot *snapshot, const struct vibe_snapshot_input *input,
                       struct vibe_snapshot_output *output) {
    if (!output) return VIBE_SNAPSHOT_BAD_INPUT;
    *output = (struct vibe_snapshot_output){.fd = -1, .fence_fd = -1};
    if (!snapshot || !input || input->plane_count != 1 || !input->width || !input->height ||
        input->width > 8192 || input->height > 8192 || input->fds[0] < 0 ||
        input->pitches[0] < input->width * 4 || input->acquire_fence_fds[0] < -1)
        return VIBE_SNAPSHOT_BAD_INPUT;
    int precision = rgb_precision(input->fourcc);
    if (!precision) return VIBE_SNAPSHOT_BAD_INPUT;
    if (snapshot->job.submitted || !make_current(snapshot) || glGetError() != GL_NO_ERROR)
        return VIBE_SNAPSHOT_CONTEXT_FAILED;

    struct copy_job *job = &snapshot->job;
    int error = VIBE_SNAPSHOT_IMPORT_FAILED;
    job->source.image = import_plane(snapshot, input->width, input->height, input->fourcc,
                                     input->fds[0], input->pitches[0], input->offsets[0], input->modifier);
    if (job->source.image == EGL_NO_IMAGE_KHR) return error;
    error = VIBE_SNAPSHOT_ALLOCATION_FAILED;
    if (input->width != snapshot->width || input->height != snapshot->height ||
        input->fourcc != snapshot->fourcc)
        discard_prepared(snapshot, true);
    if (snapshot->prepared.fd >= 0) {
        *output = snapshot->prepared;
        snapshot->prepared.fd = -1;
        glBindFramebuffer(GL_FRAMEBUFFER, job->framebuffer);
    } else if (!prepare_target(snapshot, input, precision, output)) {
        goto before_submission;
    }
    error = VIBE_SNAPSHOT_ACQUIRE_FAILED;
    if (!queue_source_wait(snapshot, input->acquire_fence_fds[0])) goto before_submission;

    static const GLfloat vertices[] = {-1, -1, 1, -1, -1, 1, 1, 1};
    glActiveTexture(GL_TEXTURE0);
    glViewport(0, 0, (GLsizei)input->width, (GLsizei)input->height);
    glDisable(GL_BLEND);
    glDisable(GL_SCISSOR_TEST);
    glDisable(GL_DITHER);
    glUseProgram(snapshot->program);
    glUniform1i(snapshot->sampler, 0);
    glVertexAttribPointer((GLuint)snapshot->position, 2, GL_FLOAT, GL_FALSE, 0, vertices);
    glEnableVertexAttribArray((GLuint)snapshot->position);
    error = VIBE_SNAPSHOT_COPY_FAILED;
    if (glGetError() != GL_NO_ERROR) goto before_submission;

    /* Bind after the acquire wait. A driver can resolve the external
     * texture when bound, so retain the source guard from this point even
     * if the bind, draw, or export reports failure. */
    job->submitted = true;
    bind_texture(snapshot, &job->source, GL_TEXTURE_EXTERNAL_OES);
    bool bound = glGetError() == GL_NO_ERROR;
    bool drawn = false;
    if (bound) {
        glDrawArrays(GL_TRIANGLE_STRIP, 0, 4);
        drawn = glGetError() == GL_NO_ERROR;
    }
    job->completion = snapshot->create_sync(snapshot->display, EGL_SYNC_NATIVE_FENCE_ANDROID, NULL);
    bool exportable = job->completion != EGL_NO_SYNC_KHR;
    if (!exportable)
        job->completion = snapshot->create_sync(snapshot->display, EGL_SYNC_FENCE_KHR, NULL);
    glFlush();
    if (drawn && exportable) {
        int fence = snapshot->export_sync(snapshot->display, job->completion);
        if (fence >= 0) {
            if (fcntl(fence, F_SETFD, FD_CLOEXEC) == 0) {
                output->fence_fd = fence;
                snapshot->width = input->width;
                snapshot->height = input->height;
                snapshot->fourcc = input->fourcc;
                return VIBE_SNAPSHOT_OK;
            }
            close(fence);
        }
    }
    if (drawn) error = VIBE_SNAPSHOT_FENCE_FAILED;
    if (!bound) error = VIBE_SNAPSHOT_IMPORT_FAILED;
    goto failure;

before_submission:
    drop_job(snapshot, true);
failure:
    if (output->fd >= 0) close(output->fd);
    *output = (struct vibe_snapshot_output){.fd = -1, .fence_fd = -1};
    return error;
}

int vibe_snapshot_poll(struct vibe_snapshot *snapshot, uint64_t timeout_ns) {
    if (!snapshot) return -1;
    if (!snapshot->job.submitted) return 1;
    if (snapshot->job.completion == EGL_NO_SYNC_KHR) return -1;
    EGLint completion = snapshot->client_wait_sync(snapshot->display, snapshot->job.completion,
                                                   0, timeout_ns);
    if (completion == EGL_TIMEOUT_EXPIRED_KHR) return 0;
    if (completion != EGL_CONDITION_SATISFIED_KHR) return -1;
    drop_job(snapshot, make_current(snapshot));
    return 1;
}

void vibe_snapshot_destroy(struct vibe_snapshot *snapshot) {
    if (!snapshot || snapshot->job.submitted) return;
    if (snapshot->context != EGL_NO_CONTEXT) {
        bool current = make_current(snapshot);
        discard_prepared(snapshot, current);
        if (current) {
            if (snapshot->program) glDeleteProgram(snapshot->program);
            (void)eglMakeCurrent(snapshot->display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT);
        }
        (void)eglDestroyContext(snapshot->display, snapshot->context);
    }
    if (snapshot->surface != EGL_NO_SURFACE) (void)eglDestroySurface(snapshot->display, snapshot->surface);
    if (snapshot->initialized) (void)eglTerminate(snapshot->display);
    if (snapshot->gbm) gbm_device_destroy(snapshot->gbm);
    if (snapshot->render_fd >= 0) close(snapshot->render_fd);
    free(snapshot);
}

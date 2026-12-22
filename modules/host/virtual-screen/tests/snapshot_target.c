/* Standalone NVIDIA check. Use the worker's EGL context for synthetic input
 * and pixel readback, without opening a display or capturing desktop content. */
#include "../src/snapshot_native.c"
#include <assert.h>
#include <sys/socket.h>
#include <sys/stat.h>

static void check_pixel(struct vibe_snapshot *s, struct vibe_snapshot_input in, bool paint, bool red) {
    struct image_texture tex = {
        .image = import_plane(s, in.width, in.height, in.fourcc, in.fds[0],
                              in.pitches[0], in.offsets[0], in.modifier),
    };
    assert(tex.image);
    bind_texture(s, &tex, GL_TEXTURE_2D);
    GLuint fbo;
    glGenFramebuffers(1, &fbo);
    glBindFramebuffer(GL_FRAMEBUFFER, fbo);
    glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex.texture, 0);
    assert(glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE);
    if (paint) {
        glClearColor(red, !red, 0, 1);
        glClear(GL_COLOR_BUFFER_BIT);
        glFinish();
    } else {
        uint8_t pixel[4];
        glReadPixels(in.width - 1, in.height - 1, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel);
        assert(pixel[0] == (red ? 255 : 0) && pixel[1] == (red ? 0 : 255));
    }
    assert(glGetError() == GL_NO_ERROR);
    glDeleteFramebuffers(1, &fbo);
    drop_image(s, &tex, true);
}

static struct vibe_snapshot_input capture(struct vibe_snapshot *s, uint32_t width,
                                          uint32_t format, bool red) {
    struct gbm_bo *bo = gbm_bo_create(s->gbm, width, 128, format,
                                      GBM_BO_USE_RENDERING | GBM_BO_USE_SCANOUT);
    assert(bo);
    struct vibe_snapshot_input in = {
        .width = width, .height = 128, .plane_count = 1, .fourcc = format,
        .modifier = gbm_bo_get_modifier(bo), .fds = {gbm_bo_get_fd(bo)},
        .pitches = {gbm_bo_get_stride(bo)}, .offsets = {gbm_bo_get_offset(bo, 0)},
        .acquire_fence_fds = {-1},
    };
    check_pixel(s, in, true, red);
    struct vibe_snapshot_output out;
    assert(vibe_snapshot_copy(s, &in, &out) == VIBE_SNAPSHOT_OK);
    assert(out.fence_fd >= 0 && out.fd >= 0 && (fcntl(out.fd, F_GETFL) & O_ACCMODE) == O_RDONLY);
    vibe_snapshot_prepare_next(s);
    assert(s->prepared.fd < 0);
    assert(vibe_snapshot_poll(s, 1000000000) == 1);
    close(in.fds[0]);
    gbm_bo_destroy(bo);
    close(out.fence_fd);
    assert(rgb_precision(out.fourcc) == rgb_precision(format));
    in.fds[0] = out.fd;
    in.pitches[0] = out.pitch;
    in.offsets[0] = out.offset;
    in.modifier = out.modifier;
    in.fourcc = out.fourcc;
    check_pixel(s, in, false, red);
    return in;
}

/* Round trip a generated plane through the real Rust snapshot worker. The
 * socket is a private pair with the test process. Use the broker's single
 * plane legacy frame layout, with no sidecars or unfinished writes. */
static void worker_copy(struct vibe_snapshot *s, struct vibe_snapshot_input in, bool red) {
    struct {
        uint8_t command, count, fences, color;
        uint32_t width, height, fourcc;
        uint64_t modifier, sequence, timestamp;
        uint8_t hdr[32];
        uint32_t pitch, offset;
    } packet = {
        .command = 6, .count = 1, .color = 1,
        .width = in.width, .height = in.height, .fourcc = in.fourcc,
        .modifier = in.modifier, .sequence = 1, .timestamp = 1,
        .pitch = in.pitches[0], .offset = in.offsets[0],
    };
    _Static_assert(sizeof(packet) == 80, "legacy frame");
    struct iovec iov = {&packet, sizeof(packet)};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } control;
    struct msghdr message = {.msg_iov = &iov, .msg_iovlen = 1,
                             .msg_control = &control, .msg_controllen = sizeof(control)};
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    header->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(header), &in.fds[0], sizeof(int));
    assert(sendmsg(STDOUT_FILENO, &message, 0) == sizeof(packet));
    assert(recvmsg(STDOUT_FILENO, &message, 0) == sizeof(packet));
    assert(!message.msg_flags && packet.command == 6 && packet.count == 1 && !packet.fences);
    header = CMSG_FIRSTHDR(&message);
    assert(header && header->cmsg_level == SOL_SOCKET && header->cmsg_type == SCM_RIGHTS);
    assert(header->cmsg_len == CMSG_LEN(sizeof(int)));
    memcpy(&in.fds[0], CMSG_DATA(header), sizeof(int));
    assert(packet.width == in.width && packet.height == in.height);
    assert(rgb_precision(in.fourcc) == rgb_precision(packet.fourcc));
    in.fourcc = packet.fourcc;
    in.modifier = packet.modifier;
    in.pitches[0] = packet.pitch;
    in.offsets[0] = packet.offset;
    check_pixel(s, in, false, red);
    close(in.fds[0]);
}

int main(int argc, char **argv) {
    assert(argc == 2 || (argc == 3 && strcmp(argv[2], "--workers") == 0));
    int fd = open(argv[1], O_RDWR | O_CLOEXEC);
    struct vibe_snapshot *s = vibe_snapshot_create(fd);
    assert(s);
    struct vibe_snapshot_input held = capture(s, 256, DRM_FORMAT_ARGB2101010, true);
    vibe_snapshot_prepare_next(s);
    int spare = s->prepared.fd;
    assert(spare >= 0);
    vibe_snapshot_prepare_next(s);
    assert(spare == s->prepared.fd);
    struct vibe_snapshot_input next = capture(s, 256, DRM_FORMAT_ARGB2101010, false);
    assert(next.fds[0] == spare);
    struct stat first, second;
    assert(fstat(held.fds[0], &first) == 0 && fstat(next.fds[0], &second) == 0);
    assert(first.st_ino != second.st_ino);
    close(next.fds[0]);
    vibe_snapshot_prepare_next(s);
    struct vibe_snapshot_input resized = capture(s, 512, DRM_FORMAT_ARGB8888, false);
    if (argc == 3) {
        for (int n = 0; n < 8; ++n) {
            worker_copy(s, held, true);
            worker_copy(s, resized, false);
        }
    }
    close(resized.fds[0]);
    check_pixel(s, held, false, true);
    close(held.fds[0]);
    vibe_snapshot_prepare_next(s);
    spare = s->prepared.fd;
    assert(spare >= 0);
    vibe_snapshot_destroy(s);
    assert(fcntl(spare, F_GETFD) < 0);
    close(fd);
}

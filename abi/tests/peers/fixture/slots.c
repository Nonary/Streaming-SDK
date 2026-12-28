/* Headless presenter fixture. It checks metadata, calls and pixel bytes.
   No GPU objects are created or imported. */
#define _POSIX_C_SOURCE 200809L
#include "slots.h"
#include "vibeshine.h"
#include <limits.h>
#include "draw_provider.h"
#include "plugin_api.h"
#include "repair_provider.h"
#include "plugin_pacing.h"
#include <assert.h>
#include <fcntl.h>
#include <unistd.h>
#include <stdlib.h>
#include <sys/mman.h>

extern const M7MediaV1 *m7_get_media_v1(void);
extern const M7PacingV1 *m7_get_pacing_v1(void);

static uint32_t device, window, owner;
static unsigned lines;
static void label(void *ctx, const char *text, int x, int y, uint32_t color) {
    /* The renderer wrote the luma byte to the window and released the
       application owner exactly once before the pacing policy took over. */
    assert(window == 'a' + 1 && owner == 1);
    assert(ctx == &lines && !lines && !strcmp(text, "sample"));
    assert(x == 10111 && y == 12 && color == 0);
    ++lines;
}
static void line(void *ctx, int x1, int y1, int x2, int y2, uint32_t color, int width) {
    assert(ctx == &lines && lines == 1);
    assert(x1 == -1 && y1 == 2 && x2 == 3 && y2 == 4 && color == 0x123456 && width == 2);
    ++lines;
}

static const M7ImageV1 pictures[] = {
    {.kind=M7_IMAGE_PICTURE, .id=19, .width=4, .height=2, .content={0,0,1,1}},
    {.kind=M7_IMAGE_SOURCE, .id=21, .name="core.video-source.test", .width=2, .height=2,
     .content={0,0,1,1}},
};
static const M7FrameMeta metadata = {0};
static const M7DrawFrameV1 frame = {
    .size=sizeof frame, .id=12, .frame=&metadata, .width=4, .height=2, .context=&device,
    .images=pictures, .image_count=2, .image_size=sizeof(M7ImageV1)
};
static void *start(const M7OpenV1 *open) {
    assert(open->size >= sizeof(M7DrawOpenV1) && open->width == 4 && open->height == 2);
    const M7DrawOpenV1 *draw = (const M7DrawOpenV1 *)open;
    assert(draw->device == &device && draw->backend == M7_DRAW_OPENGL);
    return draw->device;
}
static void finish(void *ctx) { assert(ctx == &device); }
static int32_t effect(void *ctx, const M7DrawFrameV1 *f) {
    assert(ctx == &device && f == &frame && f->id == 12);
    return m7_find_image(f, M7_IMAGE_PICTURE, NULL)->id == 19;
}
static int32_t layer(void *ctx, const M7DrawFrameV1 *f, M7LayerV1 *out) {
    assert(ctx == &device && f == &frame && out->flags == M7_LAYER_FOCUS);
    assert(out->area[0] == 0.25f && out->area[2] == 0.75f);
    out->flags |= M7_LAYER_POINTER;
    out->area[2] = 0.5f;
    return 1;
}
static void viewport(void *ctx, M7ViewportV1 *out) {
    assert(ctx == &device);
    out->source[0] = 0.25f;
    out->source[2] = 0.5f;
}
static int32_t redraw(void *ctx, uint64_t now) {
    assert(ctx == &device);
    return now == 812;
}
static const M7MediaV1 *drawer(void) {
    static const M7DrawMediaV1 table = {
        .base={.version=M7_MEDIA_ABI, .size=sizeof table, .id="core.video-draw.test",
               .contract="video-draw/2", .open=start, .close=finish},
        .effect=effect, .layer=layer, .viewport=viewport, .redraw=redraw,
    };
    return &table.base;
}
static int32_t read_image(void *ctx, uint64_t now, M7SourceImageV1 *out) {
    static const uint8_t rgba[] = "\0\xff\n12345PADDING!ABCDEFGH";
    assert(ctx == &device && out->size >= sizeof *out);
    if (!now) return 0;
    *out = (M7SourceImageV1){.size=sizeof *out, .width=2, .height=2, .id=21,
                             .format=M7_SOURCE_RGBA8, .stride=16, .pixels=rgba};
    return 1;
}
static const M7MediaV1 *source(void) {
    static const M7SourceMediaV1 table = {
        .base={.version=M7_MEDIA_ABI, .size=sizeof table, .id="core.video-source.test",
               .contract="video-source/2", .open=start, .close=finish},
        .read=read_image,
    };
    return &table.base;
}

/* Supply native presenter storage for the direct repair path. The provider
   receives no Vulkan handles and proposes one slot at the negotiated phase. */
static M7VulkanRepairScheduleV1 schedules[3];
static M7RepairFrameV1 frames[3];
static unsigned offered;

static void *repair_open(const M7OpenV1 *open) {
    const M7RepairOpenV1 *args = (const M7RepairOpenV1 *)open;
    assert(open->size >= sizeof *args && (open->flags & M7_REPAIR_VULKAN_FSR));
    assert(!args->device && args->interval_tolerance_us == 500);
    return &offered;
}
static void repair_reset(void *ctx) { *(unsigned *)ctx = 0; }
static int32_t repair_slot(void *ctx, const M7RepairFrameV1 *slot, uint32_t *rtp) {
    unsigned index = (*(unsigned *)ctx)++;
    assert(index < 3 && slot == &frames[index] && slot->frame == &metadata);
    assert(slot->id == 70 + index && slot->schedule == &schedules[index].base);
    assert(slot->schedule->refresh_us == 8333 && !slot->schedule->target_us);
    if (index == 2) return -1;
    slot->schedule->source_period_us = 16667;
    slot->schedule->target_us = slot->now_us + 250;
    if (index == 1) return 0;
    ((M7VulkanRepairScheduleV1 *)slot->schedule)->fraction = 0.5f;
    *rtp = 1477;
    return 1;
}
static void repair_close(void *ctx) {
    assert(*(unsigned *)ctx == 3);
    assert(schedules[0].base.target_us == 9250 && schedules[0].fraction == 0.5f);
    assert(schedules[1].base.target_us == 9251 && !schedules[1].fraction);
    assert(!schedules[2].base.target_us);
}
static const M7MediaV1 *repair_entry(void) {
    static const M7RepairMediaV1 table = {
        .base={.version=M7_MEDIA_ABI, .size=sizeof table, .id="core.video-repair.test",
               .contract="video-repair/2", .open=repair_open, .close=repair_close,
               .reset=repair_reset, .capabilities=M7_REPAIR_VULKAN_FSR},
        .repair=repair_slot,
    };
    return &table.base;
}

extern vs_status vibeshine_plugin_v1(uint32_t, size_t, vs_plugin *);
static vs_plugin *transfer;
static void check_claim(void) { assert(!transfer); }

static int descriptors[2] = {-1, -1};
static void close_descriptors(void) {
    for (unsigned i = 0; i < 2; ++i) {
        if (descriptors[i] >= 0) assert(close(descriptors[i]) == 0);
    }
}

const PeerSlot *peer_slot(size_t index) {
    static M7MediaEntryV1 render = m7_get_media_v1, draw = drawer, read = source;
    static M7MediaEntryV1 repair = repair_entry;
    static M7GetPacingV1 policy = m7_get_pacing_v1;
    static const M7GraphCanvas canvas = {&lines, label, line};
    static const M7ApiV1 api = {2, sizeof api};
    static const M7ImportV1 imports = {sizeof imports, "local", "1.0.0", "example", "2.0.0", &api};
    static M7SupportedV1 next = {
        sizeof next, "core.video-draw.test", "video-draw/2", "1.0.0", NULL, &device
    };
    static const PeerSlot slots[] = {
        {"render", "native.media.entry", &render, sizeof render},
        {"draw", "native.media.entry", &draw, sizeof draw},
        {"source", "native.media.entry", &read, sizeof read},
        {"repair", "native.media.entry", &repair, sizeof repair},
        {"reconstruct", "repair.vulkan.frame", &frames[0], sizeof frames[0]},
        {"original", "repair.vulkan.frame", &frames[1], sizeof frames[1]},
        {"reject", "repair.vulkan.frame", &frames[2], sizeof frames[2]},
        {"policy", "native.pacing.entry", &policy, sizeof policy},
        {"canvas", "pacing.canvas", &canvas, sizeof canvas},
        {"window", "video.window", &window, 0},
        {"owner", "video.owner", &owner, 0},
        {"device", "draw.opengl.device", &device, 0},
        {"frame", "draw.opengl.frame", &frame, sizeof frame},
        {"imports", "native.imports", &imports, sizeof imports},
        {"next", "native.supported", &next, sizeof next},
    };
    const char *mode = getenv("STREAMING_TEST_RESOURCES");
    if (!mode) return NULL;
    if (!strcmp(mode, "managers")) {
        static const PeerSlot item = {"frame", "operation.item", &owner, 0};
        return index == 0 ? &item : NULL;
    }
    if (!strcmp(mode, "bridge")) {
        static const PeerSlot payload = {"blob", "bytes", "a\0b", 3};
        return index == 0 ? &payload : NULL;
    }
    if (!strcmp(mode, "hdr")) {
        /* Only the private CPU fixture may access this test allocation.
           The runner verifies the packed output in the shared file. */
        static uint32_t pixels[16 * 16];
        static PeerSlot images[] = {
            {"gpu", "cuda.context", &device, 0},
            {"work", "cuda.frame", &owner, 0},
            {"sdr", "cuda.rgba8", pixels, sizeof pixels},
            {"pq", "cuda.rgb10a2", NULL, sizeof pixels},
        };
        if (index == 0) {
            memset(pixels, 0x34, sizeof pixels);
            int fd = open("hdr-output", O_RDWR | O_CLOEXEC);
            assert(fd >= 0);
            images[3].address = mmap(NULL, sizeof pixels, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
            assert(images[3].address != MAP_FAILED);
            assert(close(fd) == 0);
        }
        return index < sizeof images / sizeof images[0] ? &images[index] : NULL;
    }
    if (!strcmp(mode, "scheduling")) {
        /* The host declines every priority change. The device factory
           returns a binary receipt without creating a real device. */
        static const PeerSlot policy[] = {
            {"startup", "scheduling.host", &owner, 0},
            {"device", "scheduling.device", &device, 0},
        };
        return index < 2 ? &policy[index] : NULL;
    }
    if (!strcmp(mode, "diagnostics")) {
        static const PeerSlot backend = {"backend", "provider.owner", &owner, 0};
        return index == 0 ? &backend : NULL;
    }
    if (!strcmp(mode, "encoder")) {
        /* Opaque ownership tokens. No graphics operations on these addresses. */
        static const PeerSlot owners[] = {
            {"screen", "d3d11.texture", &window, 0},
            {"ready", "d3d11.fence", &owner, 0},
        };
        return index < 2 ? &owners[index] : NULL;
    }
    if (!strcmp(mode, "portable.factory")) {
        static const vs_entry_fn factory = vibeshine_plugin_v1;
        static const PeerSlot slot = {"linked", "portable.factory", &factory, sizeof factory};
        return index ? NULL : &slot;
    }
    if (!strcmp(mode, "portable.table")) {
        static vs_plugin table;
        static const PeerSlot slot = {"linked", "portable.table", &transfer, sizeof transfer};
        if (index) return NULL;
        assert(vibeshine_plugin_v1(VS_ABI_VERSION, sizeof table, &table) == VS_OK);
        transfer = &table;
        assert(atexit(check_claim) == 0);
        return &slot;
    }
    if (!strcmp(mode, "portable") || !strcmp(mode, "session")) {
        if (!strcmp(mode, "session") && index == 2) {
            /* Only the test listener compiled in this private directory. */
            static char path[PATH_MAX];
            static PeerSlot library = {"approved", "portable.library", path, 0};
            assert(getcwd(path, sizeof path));
            assert(strlen(path) + sizeof "/session.so" <= sizeof path);
            strcat(path, "/session.so");
            library.length = strlen(path);
            return &library;
        }
        /* The observer only reads metadata. Check private descriptor duplication
           and fence naming without DMA-BUF import or access to any device. */
        static PeerSlot buffers[] = {{"plane", "dmabuf.fd", NULL, 0}, {"ready", "sync.fd", NULL, 0}};
        if (index >= 2) return NULL;
        if (!index) assert(atexit(close_descriptors) == 0);
        int fd = descriptors[index] = open("/dev/null", O_RDONLY | O_CLOEXEC);
        assert(fd >= 0);
        buffers[index].address = (const void *)((uintptr_t)fd + 1);
        return &buffers[index];
    }
    assert(!strcmp(mode, "native"));
    if (index == 0) {
        next.table = drawer();
        for (unsigned i = 0; i < 3; ++i) {
            schedules[i].base.refresh_us = 8333;
            frames[i] = (M7RepairFrameV1){.size=sizeof frames[i], .id=70+i, .frame=&metadata,
                                          .now_us=9000+i, .schedule=&schedules[i].base};
        }
    }
    return index < sizeof slots / sizeof slots[0] ? &slots[index] : NULL;
}

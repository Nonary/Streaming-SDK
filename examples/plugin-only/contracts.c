// Contract checks for the public C API, independent of the player and SDL.
// Build twice as test providers and once as the application that opens them.
#include "plugin_manager.h"
#include "support_provider.h"
#include <stdio.h>
#include <string.h>

#define WRAPPER "core.video-filter.wrapper"
#define LEVELS "core.video-filter.levels"
#define PROBE "core.video-render.probe"
#define VIDEO "video-filter/1"
#define RENDER "video-render/1"

#if defined(TEST_FILTER) || defined(TEST_RENDER)
static uint32_t flags;

static void *start(const M7OpenV1 *info) {
    if (!info || info->size < sizeof(*info)) return NULL;
    fputs("probe open\n", stderr);
    flags = info->flags;
    return &flags;
}

static void finish(void *ctx) {
    if (ctx == &flags) fputs("probe close\n", stderr);
}

#ifdef TEST_FILTER
M7_MEDIA_EXPORT int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
    return !strcmp(contract, VIDEO) && count == 1 && next && next->context &&
           !strcmp(next->id, LEVELS) ? 0 : -1;
}

static int32_t fail(void *ctx, uint8_t *pixels, size_t length, const M7FrameMeta *meta) {
    if (ctx == &flags && length && meta) pixels[0] = 255;
    return -1;  // The application must discard this partially written frame.
}
#else
static int32_t submit(void *ctx, const uint8_t *pixels, size_t length, const M7FrameMeta *meta,
                      uint64_t id, uint32_t overlay) {
    (void)ctx; (void)pixels; (void)length; (void)meta; (void)id; (void)overlay;
    return 0;
}
#endif

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7MediaV1 table = {
        .version = M7_MEDIA_ABI, .size = sizeof(table), .open = start, .close = finish,
#ifdef TEST_FILTER
        .contract = VIDEO, .id = WRAPPER, .filter = fail,
#else
        .contract = RENDER, .id = PROBE, .capabilities = M7_RENDER_DECODE_OUTPUT, .submit = submit,
#endif
    };
    return &table;
}
#else
#define CHECK(expr) do { if (!(expr)) { \
    fprintf(stderr, "Failed at line %d: %s (%s)\n", __LINE__, #expr, m7_plugins_error()); \
    return 1; \
} } while (0)

int main(int argc, char **argv) {
    CHECK(argc == 3);
    M7PluginManager *manager = m7_plugins_create("org.example.contracts", "1.0.0", argv[1], argv[2]);
    CHECK(manager && m7_plugins_selected(manager, VIDEO) == 2);
    char *checked = m7_plugins_check_media(manager);
    CHECK(checked && strstr(checked, WRAPPER) && strstr(checked, LEVELS) && strstr(checked, PROBE));
    m7_plugins_free(checked);

    int opaque_window;
    M7OpenV1 info = {.size = sizeof(info), .width = 2, .height = 2, .fps = 60, .format = 1};
    for (int opt_in = 0; opt_in < 2; ++opt_in) {
        // The test renderer never dereferences the window. Real renderers need SDL_Window*.
        info.window = &opaque_window;
        info.flags = M7_VIDEO_HDR | (opt_in ? M7_RENDER_DECODE_OUTPUT : 0);
        M7PluginSession *render = m7_plugins_open(manager, RENDER, &info);
        void *ctx = NULL;
        CHECK(render && m7_plugins_get(render, 0, &ctx));
        CHECK(ctx && *(uint32_t *)ctx == info.flags);
        m7_plugins_close(render);
    }
    info.window = NULL;
    info.flags = 0;
    M7PluginSession *filters = m7_plugins_open(manager, VIDEO, &info);
    m7_plugins_destroy(manager);  // Session retains its own provider libraries.
    CHECK(filters && m7_plugins_count(filters) == 2);
    int32_t front = m7_plugins_claim(filters, "video-filter", 0);
    int32_t back = m7_plugins_claim(filters, "video-filter", 1);
    CHECK(front >= 0 && back >= 0 && front != back);
    void *ctx = NULL;
    const M7MediaV1 *table = m7_plugins_get(filters, front, &ctx);
    CHECK(table && !strcmp(table->id, WRAPPER) && ctx);
    M7FrameMeta meta = {0};
    uint8_t frame[6] = {0};
    CHECK(m7_plugins_filter(filters, frame, 5, &meta) == -1 && frame[0] == 0);
    CHECK(m7_plugins_filter(filters, frame, 6, &meta) == -1 && frame[0] == 255);
    CHECK(!m7_plugins_get(filters, front, &ctx) && !ctx);
    CHECK(m7_plugins_claim(filters, "video-filter", 0) == back);
    m7_plugins_reset(filters);
    memset(frame, 0, sizeof(frame));
    CHECK(m7_plugins_filter(filters, frame, 6, &meta) == 0);
    const uint8_t expected[] = {13, 13, 13, 13, 0, 0};
    CHECK(!memcmp(frame, expected, sizeof(frame)));
    m7_plugins_close(filters);
    return 0;
}
#endif

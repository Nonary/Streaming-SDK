// The application's original code, independent of the plugin API.
#include <stdlib.h>

typedef struct {
    size_t luma_bytes;
    unsigned gain;
} Viewer;

static void brighten(Viewer *stream, uint8_t *pixels) {
    for (size_t i = 0; i < stream->luma_bytes; ++i) {
        unsigned y = pixels[i] + stream->gain;
        pixels[i] = y > 255 ? 255 : (uint8_t)y;
    }
}

// Adapter for the existing I420 filter. Each stream keeps its own state.
#define OWNER "core.video-filter.viewer"
static const char owner_binding[] =
    "{\"contract\":\"video-filter/1\",\"id\":\"" OWNER "\","
    "\"name\":\"Viewer brightness\",\"version\":\"1.2.0\",\"settings\":["
    "{\"key\":\"enabled\",\"kind\":\"boolean\",\"label\":\"Brighten\",\"default\":true},"
    "{\"key\":\"gain\",\"kind\":\"integer\",\"label\":\"Gain\",\"min\":1,\"max\":24,\"default\":3}]}";

static void *owner_open(const M7OpenV1 *info) {
    if (!info || info->size < sizeof(M7OwnerOpenV1)) return NULL;
    Viewer *stream = ((const M7OwnerOpenV1 *)info)->owner;
    const char *gain = m7_setting(info->settings, "gain");
    if (!stream || !gain || stream->luma_bytes != (size_t)info->width * info->height) return NULL;
    stream->gain = (unsigned)atoi(gain);
    fputs("viewer open\n", stderr);
    return stream;
}

static void owner_close(void *ctx) {
    (void)ctx;  // The viewer owns this stream through close.
    fputs("viewer close\n", stderr);
}

static int32_t owner_filter(void *ctx, uint8_t *bytes, size_t n, const M7FrameMeta *frame) {
    Viewer *stream = ctx;
    if (!stream || n < stream->luma_bytes || !frame) return -1;
    brighten(stream, bytes);
    return 0;
}

static const M7MediaV1 *owner_table(void) {
    static const M7MediaV1 table = {
        .version = M7_MEDIA_ABI, .size = sizeof(table), .contract = "video-filter/1", .id = OWNER,
        .open = owner_open, .close = owner_close, .filter = owner_filter,
    };
    fputs("viewer bind\n", stderr);
    return &table;
}

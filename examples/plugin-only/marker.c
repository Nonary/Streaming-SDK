// Test provider. Log each open and close, mark the first luma sample.
// Build the same source with -DBAD_ABI for the compatibility check.
#include "media_provider.h"
#include <stdio.h>

static int token;

static void *start(const M7OpenV1 *info) {
    if (!info || info->size < sizeof(*info)) return NULL;
    fprintf(stderr, "marker open\n");
    return &token;
}

static void finish(void *ctx) {
    if (ctx == &token) fprintf(stderr, "marker close\n");
}

static int32_t mark(void *ctx, uint8_t *bytes, size_t n, const M7FrameMeta *frame) {
    if (ctx != &token || !n || !frame || !frame->tags[0]) return -1;
    bytes[0] ^= 0x80;
    return 0;
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7MediaV1 table = {
#ifdef BAD_ABI
        .version = M7_MEDIA_ABI + 1,
#else
        .version = M7_MEDIA_ABI,
#endif
        .size = sizeof(table), .contract = "video-filter/1", .id = "core.video-filter.marker",
        .open = start, .close = finish, .filter = mark,
    };
    fprintf(stderr, "marker bind\n");
    return &table;
}

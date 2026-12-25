// A normal package wrapper. It only knows its downstream provider's public ABI.
#include "media_provider.h"
#include "support_provider.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

typedef struct {
    const M7SupportedV1 *next;
} Decorator;

// m7_support_v1 and open run consecutively on the same session thread.
static _Thread_local const M7SupportedV1 *pending;

M7_MEDIA_EXPORT int32_t m7_support_v1(const char *contract, const M7SupportedV1 *next, uint32_t count) {
    if (strcmp(contract, "video-filter/1") || count != 1 || !next || !next->context ||
        !next->table || strcmp(next->contract, contract) || strcmp(next->id, "core.video-filter.viewer") ||
        !next->version || strcmp(next->version, "1.2.0")) return -1;
    pending = next;
    return 0;
}

static void *start(const M7OpenV1 *info) {
    const M7SupportedV1 *next = pending;
    pending = NULL;
    if (!info || info->size != sizeof(M7OpenV1)) return NULL;
    Decorator *ctx = malloc(sizeof(*ctx));
    if (!ctx) return NULL;
    ctx->next = next;
    fputs("decorator open\n", stderr);
    return ctx;
}

static void finish(void *ctx) {
    free(ctx);
    fputs("decorator close\n", stderr);
}

static int32_t mark(void *ctx, uint8_t *bytes, size_t n, const M7FrameMeta *frame) {
    if (!ctx || !bytes || !n || !frame) return -1;
    const M7SupportedV1 *next = ((Decorator *)ctx)->next;
    if (next) {
        const M7MediaV1 *table = next->table;
        if (table->filter(next->context, bytes, n, frame) < 0) return -1;
    }
    bytes[0] ^= 0x80;
#ifdef FAIL_WRAPPER
    return -1;  // Simulate failure after partial output.
#else
    return 0;
#endif
}

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7MediaV1 table = {
        .version = M7_MEDIA_ABI, .size = sizeof(table), .contract = "video-filter/1",
        .id = "core.video-filter.decorator", .open = start, .close = finish, .filter = mark,
    };
    fputs("decorator bind\n", stderr);
    return &table;
}

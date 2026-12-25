// A viewer's existing crop state, lent to its linked video-draw provider.
#include "draw_provider.h"

typedef struct {
    float crop[4];
    unsigned opens, draws, closes;
} View;

static const char view_binding[] =
    "{\"contract\":\"video-draw/1\",\"id\":\"core.video-draw.viewer\","
    "\"name\":\"Viewer crop\",\"version\":\"1.0.0\",\"claims\":[\"picture.view\"]}";

static void *open_view(const M7OpenV1 *info) {
    if (info->size < sizeof(M7OwnerOpenV1)) return NULL;
    const M7OwnerOpenV1 *request = (const M7OwnerOpenV1 *)info;
    View *view = request->owner;
    if (!view || !request->device || !request->detail) return NULL;
    ++view->opens;
    return view;
}

static void viewport(void *ctx, M7ViewportV1 *out) {
    View *view = ctx;
    memcpy(out->source, view->crop, sizeof(view->crop));
    ++view->draws;
}

static void close_view(void *ctx) {
    View *view = ctx;
    ++view->closes;
}

static const M7MediaV1 *view_table(void) {
    static const M7DrawMediaV1 table = {
        .base = {.version = M7_MEDIA_ABI, .size = sizeof(table),
                 .id = "core.video-draw.viewer", .contract = "video-draw/1",
                 .open = open_view, .close = close_view},
        .viewport = viewport,
    };
    return &table.base;
}

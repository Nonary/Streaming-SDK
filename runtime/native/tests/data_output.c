// External consumer. The test process chooses the destination, never the stream.
#include "provider_extensions.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef SUFFIX
#define SUFFIX "sample"
#endif

typedef struct {
    FILE *file;
    uint32_t channels, rate;
    uint64_t offset, total, frames;
} Consumer;

static void *open_stream(const M7OpenV1 *info) {
    const char *path = !strcmp(SLOT, "audio-output") ? getenv("M7_TEST_AUDIO_PATH") : NULL;
    if (!path) path = getenv("M7_TEST_OUTPUT");
    if (!path || info->size < sizeof(*info)) return NULL;
    Consumer *c = calloc(1, sizeof(*c));
    if (!c) return NULL;
    c->file = fopen(path, "ab");
    if (!c->file) { free(c); return NULL; }
    c->channels = info->channels;
    c->rate = info->rate;
    return c;
}
static void close_stream(void *p) {
    Consumer *c = p;
    fclose(c->file);
    free(c);
}
static void reset(void *p) { (void)p; }
static int32_t clock_sample(void *p, uint64_t now, M7AudioClockV1 *out) {
    const Consumer *c = p;
    *out = (M7AudioClockV1){c->frames, now, c->rate, 1};
    return 1;
}
static int32_t submit(void *p, const M7DataViewV1 *v) {
    Consumer *c = p;
    if (v->size < sizeof(*v) || v->channels != c->channels || v->rate != c->rate) return -1;
    if (v->event == M7_DATA_BEGIN) {
        if (!strcmp(v->encoding,"test/decline")) return 1;
        if (!v->descriptor || !v->descriptor_bytes || v->bytes) return -1;
        if (!strcmp(SLOT,"audio-output") &&
            (strcmp(v->encoding,"pcm_f32le") || v->frame_bytes != 4ull*v->channels)) return -1;
        return fwrite(v->descriptor, 1, v->descriptor_bytes, c->file) == v->descriptor_bytes ? 0 : -1;
    }
    if (v->event == M7_DATA_END) {
        if (c->offset || v->bytes) return -1;
        return fputs("END",c->file) >= 0 ? 0 : -1;
    }
    if (v->event != M7_DATA_CHUNK || v->offset != c->offset ||
        !v->data || !v->bytes || v->offset > v->record_bytes ||
        v->bytes > v->record_bytes - v->offset) return -1;
    if (v->offset == 0) c->total = v->record_bytes;
    if (c->total != v->record_bytes) return -1;
    if (!v->descriptor) {
        // Decoded blocks from the separate Opus worker.
        if (v->frame_bytes != 2ull*c->channels || strcmp(v->encoding,"pcm_s16le") ||
            v->bytes != v->record_bytes || v->bytes % v->frame_bytes) return -1;
        c->frames += v->bytes / v->frame_bytes;
    }
    if (fwrite(v->data, 1, v->bytes, c->file) != v->bytes) return -1;
    c->offset += v->bytes;
    if (c->offset == c->total) c->offset = 0;
    return 0;
}
M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static M7DataOutputV1 raw;
    static M7AudioOutputExV2 audio;
    M7MediaV1 base = {.version=M7_MEDIA_ABI, .id="core." SLOT "." SUFFIX,
        .contract=SLOT "/1", .open=open_stream, .close=close_stream, .reset=reset,
        .capabilities=M7_DATA_VIEW};
    if (!strcmp(SLOT,"audio-output")) {
        base.capabilities |= M7_ROLE_V2;
        base.size = sizeof(audio);
        if (getenv("M7_SHORT_VIEW")) base.size=sizeof(audio.output);
        audio = (M7AudioOutputExV2){{base,clock_sample},submit};
        return &audio.output.base;
    }
    base.size = sizeof(raw);
    raw = (M7DataOutputV1){base,getenv("M7_NO_SUBMIT") ? NULL : submit};
    return &raw.base;
}

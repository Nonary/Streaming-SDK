// One of several session hooks in a connection. Build with NAME, LOG, HOLD
// (a file to wait for), OWN and OTHER (message types) and PREPARE.
#include "session_hooks.h"
#include <stdarg.h>
#include <stdio.h>
#include <unistd.h>

typedef struct { int step; } Hook;
static Hook hook;

static void record(const char *format, ...) {
    va_list args;
    FILE *f = fopen(LOG, "a");
    va_start(args, format);
    vfprintf(f, format, args);
    va_end(args);
    fputc('\n', f);
    fclose(f);
}
static void *start(const M7OpenV1 *info) { (void)info; hook.step = 0; return &hook; }
static void finish(void *p) { (void)p; record("close"); }
static void connected(void *p, const uint8_t *data, size_t n) { (void)p; record("connected %.*s", (int)n, (const char *)data); }
static void arrival(void *p, const M7ArrivalV1 *a, const uint8_t *data) {
    (void)p; (void)a;
    record(data ? "unit" : "sample");
    // A hook that hangs. Give up after two seconds so a failed test still ends.
    for (int i = 0; HOLD[0] && access(HOLD, F_OK) && i < 2000; ++i) usleep(1000);
}
static void message(void *p, uint32_t id, const uint8_t *data, size_t n) { (void)p; (void)data; (void)n; record("got %u", id); }
static void decoded(void *p, const M7DecodedV1 *d) { (void)p; (void)d; record("decoded"); }
static int32_t poll(void *p, uint64_t now, M7ProposalV1 *out, uint8_t *data, uint32_t capacity) {
    Hook *h = p;
    (void)now; (void)capacity;
    if (h->step == 2) return M7_HOOK_IDLE;
    data[0] = 1;
    *out = (M7ProposalV1){h->step + 1, h->step ? OWN : OTHER, 1};
    ++h->step;
    return M7_HOOK_MESSAGE;
}
static void result(void *p, uint32_t tag, int32_t ok, const uint8_t *data, size_t n) {
    (void)p; (void)data; (void)n;
    record("%s %s", tag == 1 ? "other" : "own", ok ? "sent" : "refused");
}
static int32_t prepare(void *p, const uint8_t *data, size_t n) { (void)p; (void)data; (void)n; record("prepare"); return PREPARE; }

M7_MEDIA_EXPORT const M7MediaV1 *m7_get_media_v1(void) {
    static const M7SessionHooksExV1 api = {
        .hooks = {
            .base = {.version = M7_MEDIA_ABI, .size = sizeof(api), .id = "core.session-hooks." NAME,
                     .contract = "session-hooks/1", .capabilities = M7_EXTENDED_FACTS, .open = start, .close = finish},
            .connected = connected, .arrival = arrival, .decoded = decoded, .message = message, .poll = poll, .result = result,
        },
        .prepare = prepare,
    };
    return &api.hooks.base;
}

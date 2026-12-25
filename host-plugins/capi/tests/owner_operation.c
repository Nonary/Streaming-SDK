// Build as C11 or C++17. Pass a fresh private database path as argv[1].
#include "streaming_host_plugins.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#ifdef __cplusplus
#include <thread>
#endif

#define CHECK(ok) do { \
    if (!(ok)) { \
        fprintf(stderr, "line %d: %s (%s: %s)\n", __LINE__, #ok, \
                streaming_host_plugins_error_code(), streaming_host_plugins_error()); \
        exit(EXIT_FAILURE); \
    } \
} while (0)

typedef struct { int factor, calls; } Encoder;
typedef struct { int value, before, terminal, after; } Frame;

// The application's existing encoder has no SDK dependency.
static int encode(Encoder *encoder, Frame *frame) {
    ++encoder->calls;
    frame->value *= encoder->factor;
    return frame->terminal;
}

// The fixture records call order, including release of per-open state.
static char events[64];
static int states;
static void mark(char event) {
    size_t n = strlen(events);
    CHECK(n + 1 < sizeof(events));
    events[n] = event;
    events[n + 1] = 0;
}
static void expect(const char *sequence) {
    CHECK(strcmp(events, sequence) == 0);
    events[0] = 0;
}

// Reentry is rejected both while processing an item and during close.
static StreamingHostStream *busy;
static void check_busy(void) {
    if (!busy) return;
    StreamingHostStream *stream = busy;
    busy = NULL;
    Frame frame = {3, 0, 0, 0};
    CHECK(streaming_host_plugins_operation_call(stream, &frame) == -1);
    CHECK(!streaming_host_plugins_operation_status(stream));
    CHECK(streaming_host_plugins_operation_close(stream) == -1);
    CHECK(strcmp(streaming_host_plugins_error_code(), "invalid_argument") == 0);
}

static int32_t application(void *state, void *item) {
    check_busy();
    mark('O');
    return encode((Encoder *)state, (Frame *)item);
}

// Fixed fixture keys only. Use your JSON library for arbitrary settings.
static int received_session;
static void *open_gain(const char *snapshot, const void *session) {
    if (session) {
        CHECK(*(const unsigned *)session == 144);
        ++received_session;
    }
    const char *start = strstr(snapshot, "\"gain\":");
    CHECK(start && strstr(snapshot, "\"values\":{"));
    int gain = (int)strtol(start + strlen("\"gain\":"), NULL, 10);
    if (gain == 4) return NULL; // simulate a setup failure
    int *state = (int *)malloc(sizeof(*state));
    CHECK(state);
    *state = gain;
    ++states;
    return state;
}
static void close_gain(void *state) {
    check_busy();
    mark((char)('0' + *(int *)state));
    free(state);
    --states;
}

static int32_t before(void *state, void *item) {
    Frame *frame = (Frame *)item;
    mark('[');
    frame->value += *(int *)state;
    return frame->before;
}
static int32_t after(void *state, void *item) {
    Frame *frame = (Frame *)item;
    mark(']');
    frame->value -= *(int *)state;
    return frame->after;
}
static int32_t tap(void *state, void *item) {
    CHECK(!state && item);
    mark('*');
    return 0;
}
static int32_t alternative(void *state, void *item) {
    Frame *frame = (Frame *)item;
    mark('R');
    frame->value *= *(int *)state;
    return frame->terminal;
}

static const char fields[] =
    "[{\"key\":\"gain\",\"label\":\"Gain\",\"kind\":\"integer\",\"default\":2,\"min\":1,\"max\":4}]";
static StreamingHostOperation *define_encoder(StreamingHostPlugins *manager) {
    const StreamingHostPluginV1 plugins[] = {
        {"demo.offset", "Offset", fields, open_gain, close_gain, before, after, NULL},
        {"demo.tap", "Tap", NULL, NULL, NULL, tap, tap, NULL},
        {"demo.fast", "Fast", fields, open_gain, close_gain, NULL, NULL, alternative}
    };
    StreamingHostOperation *op = streaming_host_plugins_operation_register(
        manager, "demo.encode", "Encode", plugins, sizeof(plugins) / sizeof(plugins[0]));
    CHECK(op);
    return op;
}

static uint64_t save(StreamingHostPlugins *manager, const char *id, const char *values) {
    char *snapshot = streaming_host_plugins_snapshot(manager, id);
    CHECK(snapshot);
    const char *key = strstr(snapshot, "\"revision\":");
    CHECK(key);
    uint64_t revision = strtoull(key + strlen("\"revision\":"), NULL, 10);
    streaming_host_plugins_free(snapshot);
    char *entry = streaming_host_plugins_save(manager, id, revision, values);
    CHECK(entry);
    streaming_host_plugins_free(entry);
    return revision;
}

static void run(StreamingHostStream *stream, int before_code, int terminal_code, int after_code,
                int status, int output, const char *sequence) {
    Frame frame = {3, before_code, terminal_code, after_code};
    CHECK(streaming_host_plugins_operation_call(stream, &frame) == status);
    if (status == 0) CHECK(frame.value == output);
    expect(sequence);
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    StreamingHostPlugins *manager = streaming_host_plugins_open(argv[1]);
    CHECK(manager);
    Encoder encoder = {10, 0};
    const StreamingHostPluginV1 invalid[] = {
        {"demo.offset", "Offset", fields, open_gain, close_gain, before, after, NULL},
        {"demo.fast", "Fast", fields, open_gain, NULL, NULL, NULL, alternative}
    };
    CHECK(!streaming_host_plugins_operation_register(manager, "demo.encode", "Encode", invalid, 2));
    CHECK(strcmp(streaming_host_plugins_error_code(), "invalid_argument") == 0);
    CHECK(!streaming_host_plugins_entry(manager, "demo.offset")); // no partial registration
    StreamingHostOperation *op = define_encoder(manager);
    CHECK(!streaming_host_plugins_operation_open(op, NULL, &encoder, NULL));
    StreamingHostStream *plain = streaming_host_plugins_operation_open(op, application, &encoder, NULL);
    CHECK(plain && !states);
    run(plain, 0, 0, 0, 0, 30, "O");
    CHECK(encoder.calls == 1);
    CHECK(streaming_host_plugins_operation_close(plain) == 0);

    save(manager, "demo.offset", "{\"enabled\":true}");
    save(manager, "demo.tap", "{\"enabled\":true}");
    StreamingHostStream *wrapped = streaming_host_plugins_operation_open(op, application, &encoder, NULL);
    CHECK(wrapped && states == 1);
    uint64_t stale = save(manager, "demo.encode", "{\"provider\":\"demo.fast\"}");
    CHECK(!streaming_host_plugins_save(manager, "demo.encode", stale, "{\"provider\":\"demo.encode\"}"));
    CHECK(strcmp(streaming_host_plugins_error_code(), "conflict") == 0);
    save(manager, "demo.offset", "{\"gain\":3}");

    // The first stream retains both the original provider and its old offset.
    busy = wrapped;
    run(wrapped, 0, 0, 0, 0, 48, "[*O*]");
    CHECK(!busy);
    CHECK(encoder.calls == 2);
    run(wrapped, 1, 0, 0, 1, 0, "[");
    run(wrapped, 0, 1, 0, 1, 0, "[*O");
    run(wrapped, 0, -23, 0, -23, 0, "[*O");
    CHECK(strstr(streaming_host_plugins_error(), "demo.encode"));
    run(wrapped, 0, 0, 1, 1, 0, "[*O*]");
    run(wrapped, 0, 0, -15, -15, 0, "[*O*]2"); // retires offset, never replays
    CHECK(strstr(streaming_host_plugins_error(), "demo.offset"));
    CHECK(states == 0 && encoder.calls == 6);
    run(wrapped, 0, 0, 0, 0, 30, "*O*");
    CHECK(streaming_host_plugins_operation_close(wrapped) == 0);
    streaming_host_plugins_operation_destroy(op);
    streaming_host_plugins_destroy(manager);

    // Re-register after a restart. A broken selection never runs the original.
    manager = streaming_host_plugins_open(argv[1]);
    CHECK(manager);
    op = define_encoder(manager);
    save(manager, "demo.fast", "{\"gain\":4}");
    CHECK(!streaming_host_plugins_operation_open(op, application, &encoder, NULL));
    CHECK(strstr(streaming_host_plugins_error(), "demo.fast") && !states);
    save(manager, "demo.fast", "{\"gain\":2}");
    unsigned refresh = 144;
    StreamingHostStream *fast = streaming_host_plugins_operation_open(op, application, &encoder, &refresh);
    CHECK(received_session == 2); // The selected replacement and its decorator
    refresh = 60;
    CHECK(fast && states == 2);
    save(manager, "demo.offset", "{\"gain\":4}");
    StreamingHostStream *skipped = streaming_host_plugins_operation_open(op, application, &encoder, NULL);
    CHECK(skipped && states == 3);
    char *status = streaming_host_plugins_operation_status(skipped);
    CHECK(status && strstr(status, "\"skipped\":[\"demo.offset\"]"));
    streaming_host_plugins_free(status);
    run(skipped, 0, 0, 0, 0, 6, "*R*");
    CHECK(streaming_host_plugins_operation_close(skipped) == 0);
    expect("2");
    streaming_host_plugins_operation_destroy(op);
    streaming_host_plugins_destroy(manager);

    status = streaming_host_plugins_operation_status(fast);
    CHECK(status && strstr(status, "\"provider\":\"demo.fast\"") && strstr(status, "demo.offset"));
    streaming_host_plugins_free(status);
#ifdef __cplusplus
    std::thread other([fast]() {
        Frame frame = {3, 0, 0, 0};
        CHECK(streaming_host_plugins_operation_call(fast, &frame) == -1);
        CHECK(streaming_host_plugins_operation_close(fast) == -1);
        CHECK(strcmp(streaming_host_plugins_error_code(), "invalid_argument") == 0);
    });
    other.join();
#endif
    run(fast, 0, -61, 0, -61, 0, "[*R");
    CHECK(strstr(streaming_host_plugins_error(), "demo.fast"));
    run(fast, 0, 0, 0, 0, 9, "[*R*]");
    CHECK(encoder.calls == 7 && states == 2);
    busy = fast;
    CHECK(streaming_host_plugins_operation_close(fast) == 0 && !states && !busy);
    expect("32"); // outer decorator first, replacement last
    puts("Independent C host passed: decorators, replacement, revisions and cleanup");
    return EXIT_SUCCESS;
}

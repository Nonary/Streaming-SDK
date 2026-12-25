// Build with only streaming_host_plugins.h and the streaming_host_plugins_c
// library. Pass a fresh, private database path as argv[1].
#include "streaming_host_plugins.h"
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(ok) do { \
    if (!(ok)) { \
        fprintf(stderr, "line %d: %s (last manager error %s: %s)\n", \
                __LINE__, #ok, streaming_host_plugins_error_code(), streaming_host_plugins_error()); \
        exit(EXIT_FAILURE); \
    } \
} while (0)

static const char id[] = "linked.gain";
static const char schema[] =
    "{\"title\":\"Gain\",\"fields\":["
    "{\"key\":\"enabled\",\"label\":\"Enabled\",\"kind\":\"boolean\",\"default\":true},"
    "{\"key\":\"gain\",\"label\":\"Gain\",\"kind\":\"integer\",\"default\":1,\"min\":1,\"max\":4}],"
    "\"components\":[{\"kind\":\"field\",\"key\":\"enabled\"},{\"kind\":\"field\",\"key\":\"gain\"}]}";

static StreamingHostPlugins *open_host(const char *path) {
    StreamingHostPlugins *host = streaming_host_plugins_open(path);
    CHECK(host != NULL);
    CHECK(streaming_host_plugins_register_builtin(host, id, schema) == 0);
    return host;
}

typedef struct {
    uint64_t revision;
    int enabled;
    unsigned gain;
} Snapshot;

// Only this fixture's fixed keys and compact JSON. A real host can use its JSON library.
static Snapshot snapshot(char *json) {
    CHECK(json && !strstr(json, "\"invalidFields\":"));
    const char *revision = strstr(json, "\"revision\":");
    const char *values = strstr(json, "\"values\":{");
    CHECK(revision && values);
    const char *gain = strstr(values, "\"gain\":");
    int enabled = strstr(values, "\"enabled\":true") != NULL;
    CHECK(gain && (enabled || strstr(values, "\"enabled\":false")));
    Snapshot result = {
        strtoull(revision + strlen("\"revision\":"), NULL, 10),
        enabled,
        (unsigned)strtoul(gain + strlen("\"gain\":"), NULL, 10)
    };
    streaming_host_plugins_free(json);
    return result;
}

// Host-owned capture, linked processing and output. No SDK calls in the loop.
static unsigned stream(Snapshot settings) {
    unsigned total = 0;
    for (unsigned frame = 1; frame <= 4; ++frame) {
        unsigned pixel = settings.enabled ? frame * settings.gain : frame;
        total += pixel;
    }
    return total;
}

int main(int argc, char **argv) {
    CHECK(argc == 2);
    CHECK(!streaming_host_plugins_open(NULL));
    CHECK(strcmp(streaming_host_plugins_error_code(), "invalid_argument") == 0);

    StreamingHostPlugins *host = open_host(argv[1]);
    char *catalog = streaming_host_plugins_catalog(host);
    CHECK(catalog && catalog[0] == '[' && strstr(catalog, "\"id\":\"linked.gain\""));
    streaming_host_plugins_free(catalog);
    Snapshot initial = snapshot(streaming_host_plugins_entry(host, id));
    CHECK(initial.enabled && initial.gain == 1);

    CHECK(!streaming_host_plugins_save(host, id, initial.revision, "{\"gain\":5}"));
    CHECK(strcmp(streaming_host_plugins_error_code(), "invalid_value") == 0);
    Snapshot saved = snapshot(streaming_host_plugins_save(host, id, initial.revision, "{\"gain\":3}"));
    CHECK(saved.revision > initial.revision && saved.gain == 3);
    CHECK(!streaming_host_plugins_set_enabled(host, id, initial.revision, 0));
    streaming_host_plugins_free(NULL);
    CHECK(strcmp(streaming_host_plugins_error_code(), "conflict") == 0);
    CHECK(*streaming_host_plugins_error());

    char *running = streaming_host_plugins_snapshot(host, id);
    Snapshot disabled = snapshot(streaming_host_plugins_set_enabled(host, id, saved.revision, 0));
    CHECK(!disabled.enabled && disabled.revision > saved.revision);
    streaming_host_plugins_destroy(host);
    CHECK(stream(snapshot(running)) == 30 && stream(disabled) == 10);

    host = open_host(argv[1]);
    Snapshot reopened = snapshot(streaming_host_plugins_entry(host, id));
    CHECK(reopened.revision == disabled.revision && !reopened.enabled && reopened.gain == 3);
    CHECK(!streaming_host_plugins_save(host, id, saved.revision, "{\"gain\":2}"));
    CHECK(strcmp(streaming_host_plugins_error_code(), "conflict") == 0);
    Snapshot resumed = snapshot(streaming_host_plugins_set_enabled(host, id, reopened.revision, 1));
    streaming_host_plugins_destroy(host);
    CHECK(resumed.enabled && stream(resumed) == 30 && stream(reopened) == 10);
    puts("C host passed: independent frames, revision conflicts and persisted plugin settings");
    return EXIT_SUCCESS;
}

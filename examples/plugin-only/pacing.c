// A presenter keeps its own clock. Compare the same synthetic input using
// core.vrr alone and with the SDK's extra-cushion provider in front.
#include "plugin_pacing.h"
#include <stdio.h>

enum { FRAMES = 120 };

static int replay(const char *data, const char *package, int providers, uint64_t *targets) {
    M7PluginManager *manager = m7_plugins_create("org.example.pacer", "1.0.0", data, package);
    if (!manager) return 0;
    M7PluginPacing *stack = NULL;
    if (m7_plugins_selected(manager, "video-pacing/1") == providers)
        stack = m7_plugins_pacing_load(manager);
    m7_plugins_destroy(manager);
    if (!stack) return 0;

    const M7PacingV1 *api = m7_plugins_pacing_table(stack);
    const int32_t settings[] = {1, 1000, 9950, 120, 500, 1};
    Policy *policy = m7_pacing_compatible(api) ? api->open(60, 120, 1, 1, 1, 0, settings) : NULL;
    if (!policy) {
        m7_plugins_pacing_free(stack);
        return 0;
    }
    for (uint32_t i = 0; i < FRAMES; ++i) {
        const uint64_t arrival = 2000000 + i * 1000000ull / 60;
        const uint64_t now = arrival + 1200;
        const M7FrameMeta meta = {{i + 1, i * 1500, 1, 0}, arrival - 300, arrival, arrival + 100, 0, 0, 0};
        int latched = 0;
        targets[i] = api->plan(policy, &meta, now, now + 10, &latched);
        // Supply identical presentation feedback in both runs to isolate the effect.
        api->prepared(policy, now + 10, now + 100);
        api->commit(policy, i + 1, now + 200, 1, 0, now + 500);
        api->displayed(policy, i + 1, now + 500, now + 550);
    }
    api->close(policy);
    m7_plugins_pacing_free(stack);
    return 1;
}

int main(int argc, char **argv) {
    if (argc != 4) return 1;
    uint64_t base[FRAMES], wrapped[FRAMES];
    if (!replay(argv[1], argv[2], 1, base) || !replay(argv[1], argv[3], 2, wrapped)) {
        fprintf(stderr, "Could not load pacing providers: %s\n", m7_plugins_error());
        return 2;
    }
    unsigned scheduled = 0;
    for (int i = 0; i < FRAMES; ++i) {
        if (wrapped[i] != (base[i] ? base[i] + 1000 : 0)) return 3;
        scheduled += base[i] != 0;
    }
    if (!scheduled) return 4;
    printf("PASS standalone pacing, %u targets delayed by 1000 us\n", scheduled);
    return 0;
}

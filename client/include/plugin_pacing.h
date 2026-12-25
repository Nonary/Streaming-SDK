#pragma once
#include "plugin_manager.h"
#include "pacing_provider.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct M7PluginPacing M7PluginPacing;

// Register the application's linked pacing policy as its default. Supply a
// video-pacing/1 binding (up to 4096 bytes) with a unique core.vrr family ID,
// no library and no supports. Pass configure when declaring settings, or
// NULL otherwise. The manager copies the binding and only runs callbacks
// while loading selected providers. Keep code and the static table valid
// through the last stack free. Call on an idle manager. Returns 0 or -1.
int32_t m7_plugins_register_pacing(M7PluginManager *manager, const char *binding_json,
                                   M7GetPacingV1 get, M7ConfigurePacingV1 configure);

// Load the selected video-pacing/1 providers with their validated settings.
// Requires a 64-bit process. Only one pacing stack can be loaded at a time
// because the table's open function has no context argument. The stack can
// outlive the manager. On failure returns NULL and sets m7_plugins_error().
M7PluginPacing *m7_plugins_pacing_load(M7PluginManager *manager);

// Borrow the table on the loading thread. Use one open policy at a time.
// Check open for NULL. Read optional callbacks after open, which can change
// the active providers. Follow the threading rules in pacing_provider.h.
const M7PacingV1 *m7_plugins_pacing_table(const M7PluginPacing *stack);

// Join the HUD worker, close the policy via table->close, then free the
// stack once on its loading thread. NULL is accepted. All callbacks and
// the borrowed table expire here.
void m7_plugins_pacing_free(M7PluginPacing *stack);

#ifdef __cplusplus
}
#endif

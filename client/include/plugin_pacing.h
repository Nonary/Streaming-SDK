#pragma once
#include "plugin_manager.h"
#include "pacing_provider.h"

#ifdef __cplusplus
extern "C" {
#endif

typedef struct M7PluginPacing M7PluginPacing;

// Load the selected video-pacing/1 libraries with their validated settings.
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

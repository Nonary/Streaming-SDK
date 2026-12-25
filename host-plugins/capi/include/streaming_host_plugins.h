#pragma once
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Link streaming_host_plugins_c. Calls may block. Keep this manager
// with trusted host code, off the frame path. Use one call at a time per handle.
// All string inputs are borrowed NUL-terminated UTF-8 for the duration of a call.
typedef struct StreamingHostPlugins StreamingHostPlugins;

// Open a host-owned settings database. Register the schemas of trusted linked
// plugins on each open. Committed values persist across handles and restarts.
// Open returns NULL on failure. Destroy an idle handle exactly once or pass NULL.
StreamingHostPlugins *streaming_host_plugins_open(const char *database_path);
void streaming_host_plugins_destroy(StreamingHostPlugins *manager);
// Register returns 0 or -1. The JSON must be a settings Schema, including
// fields and components. Schema and edit documents are limited to 1 MiB.
// Registration never loads plugin binaries.
int32_t streaming_host_plugins_register_builtin(const StreamingHostPlugins *manager,
                                               const char *id, const char *schema_json);

// These functions return owned UTF-8 JSON or NULL. Catalog returns an array.
// Entry, save and set_enabled return one entry with id, schema, revision and
// values. Use its revision for the next edit. Save accepts a JSON object of
// changed values. set_enabled requires a boolean field named enabled and 0 or 1.
// On conflict refresh the entry before applying an edit to a new revision.
// An entry with invalidFields needs operator edits. Its displayed defaults
// are for the editor only. Do not activate it as a runtime snapshot.
char *streaming_host_plugins_catalog(const StreamingHostPlugins *manager);
char *streaming_host_plugins_entry(const StreamingHostPlugins *manager, const char *id);
// For a running stream, snapshot returns only revision and validated values.
// It fails if the stored overrides still need repair under the current schema.
char *streaming_host_plugins_snapshot(const StreamingHostPlugins *manager, const char *id);
char *streaming_host_plugins_save(const StreamingHostPlugins *manager, const char *id,
                                  uint64_t revision, const char *values_json);
char *streaming_host_plugins_set_enabled(const StreamingHostPlugins *manager, const char *id,
                                         uint64_t revision, int32_t enabled);

// Open one local update queue per host with an operator-owned inventory JSON
// file, e.g. {"bundles":{"my-host":"bundle.json"}}. No HTTP transport is used.
// The queue retains its own database reference. Destroy it once idle or pass NULL.
typedef struct StreamingHostUpdates StreamingHostUpdates;
StreamingHostUpdates *streaming_host_plugins_updates_open(const StreamingHostPlugins *manager,
                                                          const char *inventory_path);
void streaming_host_plugins_updates_destroy(StreamingHostUpdates *queue);
// These calls return owned status JSON or NULL. Request starts a background job
// for "check", "download" or "install" on one ID or all eligible IDs (NULL).
// Poll status until busy is null and inspect packages[].error. Keep the SDK
// loaded during jobs. Installation selects a release for the next launch.
char *streaming_host_plugins_updates_status(const StreamingHostUpdates *queue);
char *streaming_host_plugins_updates_request(const StreamingHostUpdates *queue,
                                            const char *action, const char *id);
// Modes are "off" (default), "check", "download" and "install". Use the latest
// status revision. Stale writes and overlapping jobs report "conflict".
char *streaming_host_plugins_updates_set_mode(const StreamingHostUpdates *queue,
                                             uint64_t revision, const char *mode);
// Call from the host service timer to schedule due checks and read status.
char *streaming_host_plugins_updates_tick(const StreamingHostUpdates *queue);
// Reverify against the trusted bundle config immediately before launch.
// Returns an owned JSON path string, JSON null for the base version or C NULL
// on error. The host owns the deployment directory and decides when to launch.
char *streaming_host_plugins_installed_bundle(const char *id, const char *bundle_path);

// A reply can outlive its manager. Return it unmodified exactly once or pass NULL.
void streaming_host_plugins_free(char *reply);

// Borrowed until the next failure on this thread. Never free these strings.
// Codes are invalid_argument, invalid_schema, invalid_value, already_registered,
// unknown_plugin, conflict, limit_exceeded, unavailable and failed.
const char *streaming_host_plugins_error_code(void);
const char *streaming_host_plugins_error(void);

#ifdef __cplusplus
}
#endif

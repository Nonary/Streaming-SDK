#pragma once
#include <stddef.h>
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

// Optional operation support for a host's existing frame/packet loop. Only
// register trusted linked code. No transport, player or SDK item type required.
typedef struct StreamingHostOperation StreamingHostOperation;
typedef struct StreamingHostStream StreamingHostStream;

// All callbacks run synchronously on the thread that opens this stream.
// Never throw or longjmp through the SDK. Borrow the item only until return.
// 0 delivers (or proceeds), 1 means idle, negative means failure. The host
// chooses how to recover. Do not retry a partial item on another provider.
typedef int32_t (*StreamingHostCall)(void *context, void *item);
typedef void *(*StreamingHostOpen)(const char *snapshot_json, const void *session);
typedef void (*StreamingHostClose)(void *context);

typedef struct StreamingHostPluginV1 {
    const char *id;
    const char *title;
    const char *fields_json; // optional array of settings Fields, not a Schema
    // Supply both callbacks or neither. Open gets a borrowed settings snapshot
    // and optional session data. Return private state or NULL on failure. Close releases
    // each successful open exactly once. Stateless callbacks receive NULL.
    StreamingHostOpen open;
    StreamingHostClose close;
    // Choose before and/or after for a decorator, or only replace for a
    // terminal. An idle before skips the inner call. Otherwise the SDK
    // forwards once on success. After runs only for a delivered item and may
    // return idle to withhold it. An error is propagated without replay.
    StreamingHostCall before;
    StreamingHostCall after;
    StreamingHostCall replace;
} StreamingHostPluginV1;

// Register once per manager. Supply count descriptors (NULL for zero).
// Descriptors are borrowed during registration. Keep callback code loaded
// through destruction of the definition and all streams. The operation's
// "provider" setting selects the application (operation id) or one replacement
// id. Each decorator has an "enabled" switch, initially false. The first
// listed decorator is outermost. Use the existing manager edit functions.
// Both register and open return NULL on failure.
StreamingHostOperation *streaming_host_plugins_operation_register(
    const StreamingHostPlugins *manager, const char *id, const char *title,
    const StreamingHostPluginV1 *plugins, size_t count);
void streaming_host_plugins_operation_destroy(StreamingHostOperation *operation);

// Open once per stream, passing the application's existing callback and
// borrowed context. Keep both valid through close. Edits affect future opens.
// The separate session value (NULL if unused) is shared with selected plugin
// factories only during open. Copy any needed values before returning.
// A failed replacement fails open. A failed optional decorator is skipped.
// The stream can outlive the manager and definition. Keep it on the opening
// thread and do not reenter it from a callback.
StreamingHostStream *streaming_host_plugins_operation_open(
    const StreamingHostOperation *operation, StreamingHostCall owner, void *context,
    const void *session);
// Returns 0 for delivery, 1 for idle, or a negative callback code (-1 for
// SDK errors). Discard a failed item. A failing decorator retires for later
// items. A normal provider error leaves the stream available for the next item.
int32_t streaming_host_plugins_operation_call(StreamingHostStream *stream, void *item);
// Owned JSON or NULL. Includes provider, selector revision, active decorators
// (id, revision), skipped decorator ids at open, and closed.
char *streaming_host_plugins_operation_status(const StreamingHostStream *stream);
// Close an idle stream exactly once or pass NULL. Returns 0 on success or
// -1 for wrong thread or reentry, leaving the stream owned by the caller.
int32_t streaming_host_plugins_operation_close(StreamingHostStream *stream);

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

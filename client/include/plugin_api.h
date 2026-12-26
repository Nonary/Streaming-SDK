#pragma once
#include <stdint.h>
#include <string.h>

// Versioned public APIs for trusted in-process plugins. Export m7_get_api_v1
// for each binding with "provides". Return a static table with an ABI version
// and byte size as its first two uint32_t fields, or NULL for an unknown API.
// This entry point must be independent of session startup and thread-safe.
typedef struct {
  uint32_t major, size;
} M7ApiV1;
typedef const M7ApiV1 *(*M7GetApiV1)(const char *name, const char *api_version);

// The source uses the spelling in the consumer's dependencies. The release
// and the version of an exported API are separate. An entry with no table
// reports a dependency with no exports.
typedef struct {
  uint32_t size;
  const char *source, *release, *name, *api_version;
  const M7ApiV1 *table;
} M7ImportV1;
typedef struct {
  uint32_t version, size;
  uint64_t (*frame_clock_us)(void);
} M7CoreV1;

// Optional m7_bind_apis_v1 is called before open, including with count == 0.
// Copy the callbacks you need. Entries, strings and core are borrowed for
// this call only. Exported tables live until your module closes. Return 0 to
// accept. A missing optional dependency contributes no entries.
typedef int32_t (*M7BindApisV1)(const char *contract, const M7CoreV1 *core,
                               const M7ImportV1 *imports, uint32_t count);
static inline const M7ApiV1 *m7_find_api(const M7ImportV1 *imports, uint32_t count,
    const char *source, const char *name, uint32_t major, uint32_t size) {
  for (uint32_t i = 0; i < count; ++i) {
    const M7ImportV1 *item = (const M7ImportV1 *)((const char *)imports + i * (uint64_t)imports->size);
    if (item->table && !strcmp(source, item->source) && !strcmp(name, item->name)
        && item->table->major == major && item->table->size >= size) return item->table;
  }
  return NULL;
}

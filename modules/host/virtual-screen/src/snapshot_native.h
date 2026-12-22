#ifndef VIBESHINE_SNAPSHOT_NATIVE_H
#define VIBESHINE_SNAPSHOT_NATIVE_H

#include <stdint.h>

struct vibe_snapshot;

struct vibe_snapshot_input {
    uint32_t width, height, fourcc, plane_count;
    uint64_t modifier;
    int32_t fds[4];
    uint32_t pitches[4], offsets[4];
    int32_t acquire_fence_fds[4];
};

struct vibe_snapshot_output {
    int32_t fd, fence_fd;
    uint32_t fourcc, pitch;
    uint64_t modifier;
    uint32_t offset, reserved;
};

_Static_assert(sizeof(struct vibe_snapshot_input) == 88, "snapshot input ABI");
_Static_assert(sizeof(struct vibe_snapshot_output) == 32, "snapshot output ABI");

enum vibe_snapshot_result {
    VIBE_SNAPSHOT_OK = 0,
    VIBE_SNAPSHOT_BAD_INPUT = -1,
    VIBE_SNAPSHOT_CONTEXT_FAILED = -2,
    VIBE_SNAPSHOT_IMPORT_FAILED = -3,
    VIBE_SNAPSHOT_ALLOCATION_FAILED = -4,
    VIBE_SNAPSHOT_ACQUIRE_FAILED = -5,
    VIBE_SNAPSHOT_COPY_FAILED = -6,
    VIBE_SNAPSHOT_FENCE_FAILED = -7,
};

/* One context on the verified render node. All calls use its owner thread. */
struct vibe_snapshot *vibe_snapshot_create(int render_fd);

/* A successful submission transfers fresh owned descriptors to the caller.
 * Keep every source descriptor and its read guard until poll returns 1,
 * including after an unsuccessful submission. */
int vibe_snapshot_copy(struct vibe_snapshot *, const struct vibe_snapshot_input *,
                       struct vibe_snapshot_output *);

/* 1: no remaining source reads. 0: timed out. -1: completion is unknown. */
int vibe_snapshot_poll(struct vibe_snapshot *, uint64_t timeout_ns);

/* After publishing a completed copy, prepare one fresh destination for
 * the same mode. Optional: copy still allocates on demand on a miss. */
void vibe_snapshot_prepare_next(struct vibe_snapshot *);

/* Call only after successful retirement. A pending copy is left intact. */
void vibe_snapshot_destroy(struct vibe_snapshot *);

#endif

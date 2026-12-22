#pragma once
#include "media_provider.h"

// session-hooks/1. Open, all callbacks and close on one private worker.
// Pointers expire on return. Callback times use the local monotonic frame clock
// in microseconds unless the member names a different clock. Zero is unknown.
enum {
    M7_BLOCK_ABANDONED, M7_BLOCK_COMPLETE, M7_BLOCK_RECOVERED, M7_BLOCK_PARTIAL
};
typedef struct {
    uint32_t frame, index, blocks, data, parity, received_data, received_parity, outcome;
} M7BlockV1;
typedef struct {
    uint32_t frame, rtp, bytes, idr, rtt_ms, variance_ms;
    uint64_t first_us, assembled_us;
} M7ArrivalV1;
typedef struct {
    uint32_t frame, rtp;
    uint64_t submitted_us, output_us;
} M7DecodedV1;
typedef struct {
    uint64_t position, time_us;
    uint32_t rate, discontinuity;
} M7AudioClockV1;
// Match by id. Only SUBMISSION carries frame and RTP. DISPLAY is a
// measured display time, REFRESH is a reference plus OS refresh counts.
enum { M7_SUBMISSION, M7_DISPLAY, M7_REFRESH, M7_PRESENT_CALL, M7_DISJOINT };
typedef struct {
    uint64_t id, time_us, observed_us;
    uint32_t kind, frame, rtp, accepted, present_refresh, sync_refresh;
} M7PresentationV1;
enum { M7_HOOK_IDLE, M7_HOOK_MESSAGE, M7_HOOK_REQUEST };
typedef struct {
    uint32_t tag;      // provider correlation, echoed to result
    uint32_t message;  // negotiated type | (variant << 16) for MESSAGE
    uint32_t length;   // bytes written to supplied buffer
} M7ProposalV1;
typedef struct {
    M7MediaV1 base;
    // JSON context includes admitted message types and selected fields.
    void (*connected)(void*, const uint8_t*, size_t);
    void (*block)(void*, const M7BlockV1*);
    // Bytes only for explicitly enabled unit observation. Otherwise NULL.
    void (*arrival)(void*, const M7ArrivalV1*, const uint8_t*);
    void (*decoded)(void*, const M7DecodedV1*);
    void (*presentation)(void*, const M7PresentationV1*);
    void (*clock)(void*, const M7AudioClockV1*);
    void (*message)(void*, uint32_t, const uint8_t*, size_t);
    // A scheduled poll may return one M7_HOOK_* proposal. REQUEST is route
    // JSON. MESSAGE is binary. A result is local acceptance or an HTTP reply.
    int32_t (*poll)(void*, uint64_t now_us, M7ProposalV1*, uint8_t*, uint32_t capacity);
    void (*result)(void*, uint32_t tag, int32_t accepted, const uint8_t*, size_t);
    void (*gap)(void*, uint64_t dropped);
} M7SessionHooksV1;

// Optional tails. Set this bit and base.size to the complete table size.
enum { M7_EXTENDED_FACTS = 128 };
typedef struct {
    uint64_t blocks, data, parity, received_data, received_parity;
} M7BlockTotalsV1;
typedef struct {
    M7BlockTotalsV1 outcomes[4]; // indexed by M7_BLOCK_*, before sample drops
    uint64_t wire_bytes, datagrams, invalid, late, reordered, duplicates;
    uint64_t idr_requests, rfi_requests, assembled, decoded, decode_us;
    uint64_t queue_depth, queue_drops, skipped, decode_errors;
    uint64_t frames_complete, frames_recovered, frames_lost;
} M7CountersV1;
typedef struct {
    M7SessionHooksV1 hooks;
    // With check_prepare, inspect the operation reply JSON before launch.
    // 1 accepts, 0 refuses without release, any other result aborts with release.
    int32_t (*prepare)(void*, const uint8_t*, size_t);
    // Session totals and current queue depth before each scheduled sample poll.
    void (*counters)(void*, const M7CountersV1*);
} M7SessionHooksExV1;

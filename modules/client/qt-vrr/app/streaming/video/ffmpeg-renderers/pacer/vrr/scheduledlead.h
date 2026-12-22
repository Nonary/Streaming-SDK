#pragma once
#include <stdint.h>

// DXGI rejects a scheduled frame more than 40 ms ahead at enqueue.
// Leave unbuffered stale timestamps and the actual admission check intact.
#define M7_VRR_QUEUE_HORIZON_US UINT64_C(40000)

// Both the Composition wait and the scheduled VRR release trials use this
// same lead. This is an opportunity to submit, never a later deadline.
static inline uint64_t m7_vrr_submission_lead_us(uint64_t display_period_us) {
    const uint64_t lead = display_period_us / 5;
    return lead < 1600 ? lead : 1600;
}

// Discard stale service and admission feedback after a pause.
#define M7_VRR_FEEDBACK_STALE_US UINT64_C(250000)

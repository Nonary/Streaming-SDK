#pragma once
#include <stdint.h>

// Zero signals missing timing. Exceedance counts remain diagnostic.
static inline uint64_t m7_interval_error(uint64_t actual, uint64_t reference) {
    return actual > reference ? actual-reference : reference-actual;
}
static inline int m7_interval_miss(uint64_t actual, uint64_t reference, uint64_t tolerance) {
    return actual && reference && m7_interval_error(actual,reference) > tolerance;
}
// M6 charges only the excess outside the tolerance, in proportion to the
// intended motion step. Weight that fraction by actual time on screen.
typedef struct {
    double loss_us;
    uint64_t duration_us;
} M7Severity;

static inline M7Severity m7_severity(uint64_t actual, uint64_t intended, uint64_t tolerance) {
    M7Severity s = {0.,0};
    if (actual && intended) {
        s.duration_us = actual;
        const uint64_t error = m7_interval_error(actual,intended);
        if (error > tolerance) {
            const uint64_t excess = error-tolerance;
            s.loss_us = excess >= intended ? actual : actual * ((double)excess/intended);
        }
    }
    return s;
}
static inline void m7_add_severity(M7Severity *s, M7Severity sample) {
    s->duration_us += sample.duration_us;
    s->loss_us += sample.loss_us;
}
static inline void m7_remove_severity(M7Severity *s, M7Severity sample) {
    s->duration_us -= sample.duration_us;
    s->loss_us -= sample.loss_us;
    if (!s->duration_us || s->loss_us < 0.) s->loss_us = 0.;
}
static inline double m7_loss_fraction(M7Severity s) {
    return s.duration_us ? s.loss_us/s.duration_us : 0.;
}
static inline int m7_severity_met(M7Severity s, uint64_t goal_ppm) {
    return s.duration_us && s.loss_us*1000000. <= s.duration_us*(1000000ULL-goal_ppm);
}

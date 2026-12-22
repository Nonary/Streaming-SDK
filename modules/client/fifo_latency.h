#pragma once
#include <stdint.h>
#include <string.h>

// Five seconds at the fastest supported refresh, with the same spare
// capacity as the display history. All storage is allocated at open.
enum { M7_DELAY_WINDOW_US = 5000000, M7_DELAY_COUNT = 5032 };

typedef struct {
    uint64_t time;
    uint32_t delay, base;
} M7DelaySample;

typedef struct {
    M7DelaySample samples[M7_DELAY_COUNT];
    uint32_t delays[M7_DELAY_COUNT], bases[M7_DELAY_COUNT];
    unsigned head, count;
    uint64_t last;
} M7FifoLatency;

static inline unsigned m7_delay_position(const uint32_t *values, unsigned n, uint32_t value)
{
    unsigned lo = 0;
    while (lo < n) {
        unsigned mid = lo+(n-lo)/2;
        if (values[mid] < value) lo = mid+1;
        else n = mid;
    }
    return lo;
}

static inline void m7_delay_remove(uint32_t *values, unsigned n, uint32_t value)
{
    unsigned i = m7_delay_position(values,n,value);
    memmove(values+i,values+i+1,(n-i-1)*sizeof(*values));
}

static inline void m7_delay_insert(uint32_t *values, unsigned n, uint32_t value)
{
    unsigned i = m7_delay_position(values,n,value);
    memmove(values+i+1,values+i,(n-i)*sizeof(*values));
    values[i] = value;
}

static inline void m7_delay_observe(M7FifoLatency *w, uint64_t time, uint32_t delay, uint32_t base)
{
    if (!time || time <= w->last) return;
    while (w->count && (w->count == M7_DELAY_COUNT ||
           time-w->samples[w->head].time >= M7_DELAY_WINDOW_US)) {
        const M7DelaySample old = w->samples[w->head];
        m7_delay_remove(w->delays,w->count,old.delay);
        m7_delay_remove(w->bases,w->count,old.base);
        w->head = (w->head+1)%M7_DELAY_COUNT;
        --w->count;
    }
    // Keep the offset at which each original would have no extra delay.
    // This lets the ramp account for increases since that flip, without
    // subtracting the same stale P95 overshoot again on every picture.
    w->samples[(w->head+w->count)%M7_DELAY_COUNT] = (M7DelaySample){time,delay,base};
    m7_delay_insert(w->delays,w->count,delay);
    m7_delay_insert(w->bases,w->count,base);
    ++w->count;
    w->last = time;
}

// Nearest rank: at most floor(N/20) samples can exceed the allowance.
static inline unsigned m7_delay_p95(const M7FifoLatency *w)
{
    return w->count ? w->delays[w->count-1-w->count/20] : 0;
}

#include "sdl_snapshot.h"
#include "capture_clock.h"
#include "../../modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/capturelatency.h"
#include <cstdio>
#include <cstring>
#include <new>

// One SDL presentation thread owns the history. Reuse Moonlight's bounded
// per-ID records, freshness limits and percentile/coverage calculations.
struct SdlTiming {
    CaptureLatency capture, modeled;
    M7CaptureClock previous{};
    uint64_t host = 0;
    PresentationTiming history{};
    struct Frame {
        M7GraphFrame point{};
        uint64_t target = 0, display = 0;
    } frames[HUD_N];
    unsigned next = 0, count = 0, epoch = 1;
};
SdlTiming *ml_timing_open() { return new (std::nothrow) SdlTiming; }
void ml_timing_close(SdlTiming *t) { delete t; }
void ml_timing_reset(SdlTiming *t) {
    t->capture.clear();
    t->modeled.clear();
    t->host = 0;
    t->history = {};
    t->next = t->count = 0;
    ++t->epoch;
}

void ml_timing_frame(SdlTiming *t, uint64_t id, uint64_t submit, uint64_t target,
                     uint64_t start, uint64_t prepared) {
    auto& history = t->history;
    if (!submit) return;
    if (submit < history.last_submit) ml_timing_reset(t);
    auto& entry = t->frames[t->next];
    entry = {};
    auto& point = entry.point;
    point.frame = id;
    point.submitted_us = submit;
    entry.target = target;
    if (t->count) {
        const auto& prev = t->frames[(t->next + HUD_N - 1) % HUD_N];
        point.submit_interval_us = submit - prev.point.submitted_us;
        if (prev.target && target > prev.target)
            point.target_interval_us = target - prev.target;
    }
    t->next = (t->next + 1) % HUD_N;
    if (t->count < HUD_N) ++t->count;
    timing_interval(&history.cpu, &history.last_submit, submit);
    if (start && start <= prepared && prepared <= submit && prepared - start <= 2000000)
        timing_record(&history.prep, submit, prepared - start);
}

unsigned ml_sdl_points(const SdlTiming *t, M7GraphFrame *out, unsigned capacity) {
    unsigned count = std::min(t->count, capacity);
    for (unsigned i = 0; i < count; ++i)
        out[i] = t->frames[(t->next + HUD_N - count + i) % HUD_N].point;
    return count;
}

// Join the callback to its own accepted frame. Missing, duplicate and
// out-of-order feedback cannot create a display interval across a gap.
static void confirmed_display(SdlTiming *t, uint64_t id, uint64_t at) {
    auto& h = t->history;
    if (at <= h.last_flip) return;
    for (unsigned i = 0; i < t->count; ++i) {
        const auto index = (t->next + HUD_N - i - 1) % HUD_N;
        auto& entry = t->frames[index];
        if (entry.point.frame != id) continue;
        if (entry.display || at < entry.point.submitted_us || at - entry.point.submitted_us > 100000) return;
        entry.display = at;
        const auto& previous = t->frames[(index + HUD_N - 1) % HUD_N];
        if (i + 1 < t->count && previous.display && at - previous.display < M7_FLIP_STALE_US) {
            entry.point.display_interval_us = at - previous.display;
            entry.point.display_kind = 1;
            timing_record(&h.flip, at, at - previous.display);
        }
        h.last_flip = at;
        if (entry.target) {
            int64_t error = int64_t(at) - int64_t(entry.target);
            if (error >= INT32_MIN && error <= INT32_MAX) timing_record(&h.error, at, error);
        }
        return;
    }
}

M7CaptureSample ml_timing_submit(SdlTiming *t, uint64_t id, uint64_t submit, const M7FrameMeta *meta) {
    Overlay::TimingGraphInput g{};
    g.submitted = g.idValid = true;
    g.submissionId = id;
    g.submissionUs = submit;
    if (!meta) return {};
    M7CaptureClock clock{};
    uint64_t mapped;
    const auto host = meta->capture_host_us;
    if (host && ml_capture_clock(host, &clock) &&
        CaptureLatency::mapCaptureTime(host,clock.offset_us,mapped) && mapped <= submit &&
        submit-mapped < 5000000) {
        if (!t) return {mapped,clock.uncertainty_us};
        const auto distance = host < t->host ? t->host-host : host-t->host;
        if (t->host && (clock.generation != t->previous.generation ||
            std::abs((long double)clock.offset_us - t->previous.offset_us) >
            (long double)clock.uncertainty_us + t->previous.uncertainty_us + distance / 2000.L))
            t->capture.clear();
        t->previous = clock;
        t->host = host;
        t->capture.record(g, host, clock.offset_us, clock.uncertainty_us, 0);
        return {mapped,clock.uncertainty_us};
    } else if (t) {
        if (host) { t->capture.clear(); t->host = 0; }
        if (meta->modeled_lead_us && meta->receive_us > meta->modeled_lead_us)
            t->modeled.record(g, meta->receive_us-meta->modeled_lead_us, 0, 0, 0);
    }
    return {};
}

void ml_timing_display(SdlTiming *t, uint64_t id, uint64_t timestamp, uint64_t error, int hardware) {
    Overlay::TimingGraphInput g{};
    if (hardware) confirmed_display(t, id, timestamp);
    g.displayValid = true;
    g.displayId = id;
    g.displayUs = timestamp;
    using Vrr13::PresentationTimeKind;
    const auto kind = hardware ? PresentationTimeKind::DisplayEvent : PresentationTimeKind::DisplayEstimate;
    t->capture.record(g, 0, 0, 0, error, kind);
    t->modeled.record(g, 0, 0, 0, error, kind);
}

static CaptureLatencyStats capture_stats(SdlTiming *t, uint64_t now) {
    M7CaptureClock clock{};
    if (t->host && (!ml_capture_clock(0, &clock) || clock.generation != t->previous.generation)) {
        t->capture.clear();
        t->host = 0;
    }
    return t->capture.stats(now);
}

int ml_sdl_snapshot(SdlTiming *t, uint64_t now, void *tracker, unsigned fps, unsigned hz,
                    M7TimingSnapshot *out, size_t size) {
    if (!t || !out || size != sizeof(*out)) return 0;
    *out = m7_snapshot(&t->history, now, M7_PATH_TIMED, fps, hz, t->epoch);
    ml_stats_read(now, &out->stream);
    int32_t flip = -1;
    M7RepaintStats repaint = ml_stats_repaint();
    M7PacingScore score{};
    ml_feedback_snapshot(tracker, now, &out->policy, &flip, &repaint, &score);
    // Keep modeled starts and software display estimates in the annotated HUD
    // only. The feed has no endpoint for a compositor-estimated timestamp.
    using Vrr13::PresentationTimeKind;
    const auto c = capture_stats(t, now);
    if (c.valid && (c.displayKind == PresentationTimeKind::Unavailable ||
                    c.displayKind == PresentationTimeKind::DisplayEvent)) {
        auto& capture = out->capture;
        capture.median_us = c.medianUs;
        capture.p95_us = c.p95Us;
        capture.uncertainty_us = c.uncertaintyUs;
        capture.eligible = c.eligible;
        capture.displayed = c.displayed;
        capture.endpoint = c.displayKind == PresentationTimeKind::DisplayEvent ?
            M7_CAPTURE_DISPLAY : M7_CAPTURE_SUBMIT;
    }
    return 1;
}

void ml_timing_compact(SdlTiming *t, uint64_t now, const M7PolicyStats *policy,
                       const M7PacingScore *score, const M7DisplayHud *displayHud, int32_t flip, M7CompactText *compact) {
    using Vrr13::PresentationTimeKind;
    auto s = capture_stats(t, now);
    bool modeled = false;
    if (!s.valid || s.displayKind == PresentationTimeKind::Unavailable) {
        const auto fallback = t->modeled.stats(now);
        if (fallback.valid && (!s.valid || fallback.displayKind != PresentationTimeKind::Unavailable)) {
            s = fallback;
            modeled = true;
        }
    }
    M7CaptureStats capture{};
    if (s.valid) {
        const bool matched = s.displayKind != PresentationTimeKind::Unavailable;
        capture.median_us = s.medianUs;
        capture.p95_us = s.p95Us;
        capture.uncertainty_us = s.uncertaintyUs;
        capture.eligible = s.eligible;
        capture.displayed = s.displayed;
        capture.endpoint = matched ? (modeled ? M7_CAPTURE_MODELED_RENDER : M7_CAPTURE_DISPLAY)
                                   : (modeled ? M7_CAPTURE_MODELED_SUBMIT : M7_CAPTURE_SUBMIT);
    }
    ml_stats_compact_score(policy, score, displayHud, &capture, nullptr, flip, compact);
    if (!s.valid) compact->latency[0] = 0;
    else {
        const auto kind = s.displayKind;
        const char *end = kind == PresentationTimeKind::DisplayEvent ? "OS flip" :
                          kind == PresentationTimeKind::DisplayEstimate ? "estimated flip" : "submit only";
        const size_t len = std::strlen(compact->latency);
        std::snprintf(compact->latency+len,sizeof compact->latency-len,
                      " | 5 s, %s%s",modeled ? "modeled start, " : "",end);
    }
}

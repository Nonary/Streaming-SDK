#pragma once

#include "qt-vrr/app/streaming/video/performancestats.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/inputbuffer.h"
#include "qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/presenttiming.h"
#include <algorithm>
#include <cstdio>
#include <string>

// Presentation only: these values never become controller feedback.
namespace DetailedPolicyStats {
struct Snapshot {
    bool vrr = false, adaptive = false, atLimit = false;
    uint64_t bufferUs = 0;
    // Only scheduling delay remaining above readiness and display spacing.
    uint64_t smoothingUs = 0;
    M7PolicyStats pacing{};
    uint64_t nowUs = 0;
    Vrr13::InputGoalBuffer::Stats input;
    M7PacingScore score{};
    // Display error added after submission, judged against the plan. Source
    // timestamp jitter is the host's cadence, not a display error.
    Vrr13::PresentTiming::Stats present;
};

inline bool fresh(uint64_t atUs, uint64_t nowUs)
{
    return atUs && nowUs >= atUs && nowUs - atUs <= 1000000;
}

inline std::string formatVrr(const Snapshot& s)
{
    if (!s.vrr) return "VRR pacing: inactive\n";

    char buffer[96], coverage[192] = {}, present[128], text[1024];
    const double totalMs = (s.bufferUs + s.smoothingUs) / 1000.0;
    if (s.adaptive && s.input.samples)
        std::snprintf(buffer, sizeof(buffer), "%.2f ms%s (input target %.2f%s)",
            totalMs, s.atLimit ? " at limit" : "",
            s.input.targetUs / 1000.0, s.input.tailUncertain ? " learning" : "");
    else
        std::snprintf(buffer, sizeof(buffer), "%.2f ms%s",
            totalMs, s.atLimit ? " at limit" : "");

    const PerformanceStats::ScoreText score(s.score, s.pacing);
    // Input coverage is separate: a late input may still present smoothly.
    if (s.adaptive) {
        if (s.input.recentEligible) {
            const auto covered = s.input.recentEligible - std::min(s.input.recentMissed, s.input.recentEligible);
            std::snprintf(coverage, sizeof(coverage), "Input coverage: %.2f%%\n",
                100.0 * double(covered) / double(s.input.recentEligible));
        }
        else std::snprintf(coverage, sizeof(coverage), "Input coverage: N/A\n");
        if (s.input.reportingWindowUs) {
            char recent[32], history[32];
            const auto percent=[](char* out, uint64_t count, uint64_t misses) {
                if (count) std::snprintf(out, 32, "%.2f%%", 100.0 * double(count-std::min(count,misses))/double(count));
                else std::snprintf(out, 32, "N/A");
            };
            percent(recent, s.input.reportingEligible, s.input.reportingMissed);
            percent(history, s.input.recentEligible, s.input.recentMissed);
            std::snprintf(coverage, sizeof(coverage), "Input coverage (%llus): %s | %llus %s\n",
                static_cast<unsigned long long>(s.input.reportingWindowUs/1000000), recent,
                static_cast<unsigned long long>(s.input.windowUs/1000000), history);
        }
    }

    if (s.present.intervals && fresh(s.present.lastObservedUs, s.nowUs))
        std::snprintf(present, sizeof(present), "%.2f%% >%.2f ms | hitches %llu | worst +%.1f ms",
            s.present.issuePercent(), s.pacing.tolerance_us / 1000.0,
            static_cast<unsigned long long>(s.present.hitches), s.present.worstAddedUs / 1000.0);
    else if (fresh(s.present.lastPausedUs, s.nowUs))
        std::snprintf(present, sizeof(present), "paused below VRR range");
    else std::snprintf(present, sizeof(present), "N/A (no recent display feedback)");

    std::snprintf(text, sizeof(text),
        "VRR buffer: %s\n"
        "%s\n%s\n%s\n%s\n"
        "%s"
        "Present timing issues (30s): %s\n",
        buffer, score.heading, score.counts, score.history, score.raw,
        coverage, present);
    return text;
}
}

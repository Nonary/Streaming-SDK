#pragma once

#include "../../../../pacing_text.h"
#include "../../../../stream_stats.h"
#include <cstdint>
#include <cstdio>
#include <string>

namespace PerformanceStats {
struct ScoreText {
    char heading[96], counts[112], history[112], raw[128];

    ScoreText(const M7PacingScore& s, const M7PolicyStats& plan)
    {
        char percent[16];
        m7_pacing_percent(percent,&plan,&s);
        std::snprintf(heading, sizeof(heading), "Smoothness: %s | Goal: %.2f%%",
                      percent, plan.goal_ppm / 10000.0);
        std::snprintf(counts, sizeof(counts), "%s: Failed %llu/%llu eligible | %llu unavoidable excluded",
                      s.display ? "Display" : "Handoff",
                      static_cast<unsigned long long>(s.failed), static_cast<unsigned long long>(s.eligible),
                      static_cast<unsigned long long>(s.unavoidable));
        char worst[32] = "N/A";
        if (s.eligible || s.unavoidable)
            std::snprintf(worst, sizeof(worst), "%.3f ms", s.worst_us / 1000.0);
        std::snprintf(history, sizeof(history), "History %.1f/%.0f s | Tolerance %.2f ms | Worst error %s",
                      s.history_us / 1e6, s.window_us / 1e6, plan.tolerance_us / 1000.0, worst);
        std::snprintf(raw, sizeof(raw), "Raw misses %llu/%llu | Display matched %llu/%llu accepted",
                      static_cast<unsigned long long>(s.failed + s.unavoidable),
                      static_cast<unsigned long long>(s.eligible + s.unavoidable),
                      static_cast<unsigned long long>(s.matched), static_cast<unsigned long long>(s.accepted));
    }
};

inline std::string formatVrr(const M7PolicyStats& plan, const M7PacingScore* score,
                             const M7DisplayHud* displayHud, int32_t flipDelayUs)
{
    // Timed Vulkan can see asynchronous GPU completion. Other presenters
    // supply the effective plan after preparation and display constraints.
    char budget[40]="N/A", flip[32]="N/A", packet[32]="N/A", recent[16]="N/A";
    if (displayHud && displayHud->timed) {
        if (displayHud->buffer_us >= 0)
            std::snprintf(budget,sizeof budget,"%.2f ms",displayHud->buffer_us/1000.);
    } else {
        std::snprintf(budget,sizeof budget,"%.2f ms",(double(plan.applied_us)+plan.extra_us)/1000.);
    }
    if (displayHud) {
        if (displayHud->packet_median_us)
            std::snprintf(packet,sizeof packet,"%.2f ms",displayHud->packet_median_us/1000.);
        if (displayHud->limit_us || displayHud->submit_median_us)
            flipDelayUs = displayHud->submit_median_us ? int32_t(displayHud->submit_median_us) : -1;
        if (displayHud->recent) {
            M7PacingScore shortWindow{};
            shortWindow.window_us = 5000000;
            shortWindow.eligible = displayHud->recent;
            shortWindow.failed = displayHud->missed;
            auto recentPlan = plan;
            m7_publish_score(&recentPlan,&shortWindow,displayHud->severity);
            m7_pacing_percent(recent,&recentPlan,&shortWindow);
        }
    }
    if (flipDelayUs >= 0) std::snprintf(flip,sizeof flip,"%.2f ms",flipDelayUs/1000.);
    char text[384];
    char history[64]={}, counts[100]={}, span[24]={};
    if (score && score->window_us) {
        std::snprintf(span,sizeof span," %.0f/%.0fs",score->history_us/1e6,score->window_us/1e6);
        std::snprintf(history,sizeof history," | Tol %llu us",
                      static_cast<unsigned long long>(plan.tolerance_us));
        std::snprintf(counts,sizeof counts," | %s misses %llu/%llu | Excl. %llu",
                      score->display ? "Display" : "Handoff",
                      static_cast<unsigned long long>(score->failed),
                      static_cast<unsigned long long>(score->eligible),
                      static_cast<unsigned long long>(score->unavoidable));
    }
    char percent[16];
    m7_pacing_percent(percent,&plan,score);
    std::snprintf(text,sizeof text,
        "VRR buffer: %s | Smooth VRR: %s | Smoothness 5s: %s\n"
        "Smoothness%s: %s | Goal: %.2f%%%s\n"
        "Submit-flip p50: %s | Packet-flip p50: %s%s\n",
        budget,displayHud ? (displayHud->smooth ? "on" : "off") : "N/A",recent,
        span,percent,plan.goal_ppm/10000.,counts,flip,packet,history);
    return text;
}
}

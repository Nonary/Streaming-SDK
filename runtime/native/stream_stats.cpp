#include "stream_stats.h"
#include "../../modules/client/qt-vrr/app/settings/vrrtimingoptions.h"
#include "../../modules/client/qt-vrr/app/streaming/video/incomingframetiming.h"
#include <algorithm>
#include <cstring>
#include <mutex>
#include "legacy_smoothness.h"
#include "../../modules/client/qt-vrr/app/streaming/video/performancestats.h"
namespace {
// common-c admits one session per process. Its callback and SDL render thread
// share counters only; never do formatting or GPU work under this lock.
std::mutex lock;
M7StreamStats window{}, completed{};
M7RepaintStats sessionRepaints{};
// Completed Vulkan pictures lag submission by two slots. Keep their own
// denominator and expire them on the same 100 ms grid as the score.
struct PixelCounts { uint64_t frames, edited, pixels, changed; };
PixelCounts video{}, pixelHistory[3000]{};
uint64_t pixelTick, pixelReport, pixelBuckets;
// Vulkan timestamps arrive on slot reuse, independently of CPU Present and
// decode-queue observations. Count only draws with a completed measurement.
uint64_t drawSum, drawSamples;
uint64_t since;
uint32_t seq;
bool haveSeq;
IncomingFrameTiming cadence;
LegacySmoothness legacy;
// Same 10 completed 250-ms buckets as Qt's BandwidthTracker(10,250).
struct Bucket { uint64_t index, bytes; bool valid; } bandwidth[11];
double mbps(uint64_t now) {
    const auto index=now/250000; uint64_t bytes=0, span=0;
    for (const auto& b : bandwidth) if (b.valid && index>b.index && index-b.index<=10) {
        bytes+=b.bytes; span=std::max(span,index-b.index);
    }
    return span ? bytes*8.0/(span*250000.) : 0.;
}
void roll(uint64_t now) {
    if (now > since && now - since >= 1000000) {
        if (window.live) {
            const auto score=cadence.score(); window.host_pacing_valid=score.has_value();
            window.host_pacing_percent=score.value_or(0); window.received_mbps=mbps(now);
        }
        if (drawSamples)
            window.gpu_draw_us = uint32_t((drawSum + drawSamples / 2) / drawSamples);
        drawSum = drawSamples = 0;
        window.duration_us = now - since;
        completed = window; window = {}; since = now;
    }
}

// Work in tenths of a millisecond so the displayed ± still covers the
// median after rounding the center to the HUD's precision.
uint64_t ceilTenths(uint64_t us) {
    return us/100 + (us%100 != 0);
}
uint64_t nearestTenths(uint64_t us) {
    return us/100 + (us%100 >= 50);
}

void captureText(const M7CaptureStats& c, const M7CaptureWindow* window, char* text, size_t size) {
    const bool submit = c.endpoint == M7_CAPTURE_SUBMIT || c.endpoint == M7_CAPTURE_MODELED_SUBMIT;
    const bool render = c.endpoint == M7_CAPTURE_DISPLAY || c.endpoint == M7_CAPTURE_MODELED_RENDER;
    const bool clockBound = c.endpoint == M7_CAPTURE_SUBMIT || c.endpoint == M7_CAPTURE_DISPLAY;
    const bool modeled = c.endpoint == M7_CAPTURE_MODELED_SUBMIT || c.endpoint == M7_CAPTURE_MODELED_PRESENT ||
                         c.endpoint == M7_CAPTURE_MODELED_RENDER;
    const bool refresh = c.endpoint == M7_CAPTURE_BOUNDED_REFRESH || c.endpoint == M7_CAPTURE_REFRESH_ESTIMATE;
    char median[48]="N/A", p95[48]="N/A", error[32]="N/A";
    if ((refresh || c.endpoint == M7_CAPTURE_PRESENT_WINDOW) && window) {
        const auto& w = *window;
        // In fixed V-Sync, the provider matched the frame to a specific refresh.
        // A late (or fast) poll changes the bound, not which refresh it was.
        auto point = [refresh](uint64_t estimate, uint64_t low, uint64_t high) {
            return refresh ? estimate : low + (high-low)/2;
        };
        if (w.median_low_us <= w.median_high_us && w.p95_low_us <= w.p95_high_us) {
            const auto m = point(c.median_us,w.median_low_us,w.median_high_us);
            const auto p = point(c.p95_us,w.p95_low_us,w.p95_high_us);
            if (m >= w.median_low_us && m <= w.median_high_us && p >= w.p95_low_us && p <= w.p95_high_us) {
                const auto center = nearestTenths(m);
                const auto margin = (std::max)(center-w.median_low_us/100,ceilTenths(w.median_high_us)-center);
                std::snprintf(median,sizeof median,"%.1f",center/10.);
                std::snprintf(p95,sizeof p95,"%.1f",nearestTenths(p)/10.);
                std::snprintf(error,sizeof error,"%.1f",margin/10.);
            }
        }
    } else if (clockBound || modeled) {
        std::snprintf(median,sizeof median,"%.1f",c.median_us/1000.);
        std::snprintf(p95,sizeof p95,"%.1f",c.p95_us/1000.);
        if (clockBound)
            std::snprintf(error,sizeof error,"%.1f",ceilTenths(c.uncertainty_us)/10.);
    }
    std::snprintf(text,size,"Capture-to-%s: median %s / p95 %s / \xC2\xB1%s ms",
                  submit ? "Submit" : render ? "Render" : "Present",median,p95,error);
}
}
void ml_stats_start(uint64_t now,const int32_t *settings) {
    std::lock_guard guard(lock); window = completed = {}; since = now;
    sessionRepaints = {};
    video = {};
    pixelTick = now/100000;
    pixelReport = now;
    std::fill_n(pixelHistory,3000,PixelCounts{});
    drawSum = drawSamples = 0;
    VrrTimingOptions opts{};
    if (settings && settings[0]) {
        opts={settings[1],settings[2],settings[3],settings[4]};
        pixelBuckets=opts.resolved(0).historySeconds*10;
        cadence = IncomingFrameTiming(opts.resolved(0).toleranceUs, opts.resolved(0).historySeconds);
    } else {
        pixelBuckets=0;
        cadence = IncomingFrameTiming{}; // host diagnostic, not a fixed buffer target
    }
    haveSeq = false; legacy={};
    std::fill(std::begin(bandwidth),std::end(bandwidth),Bucket{});
}
void ml_stats_input(uint64_t now,uint32_t sequence,uint32_t rtp,int live,uint32_t host,uint32_t rtt,uint32_t variance,uint32_t bytes,uint64_t first,uint64_t assembled) {
    std::lock_guard guard(lock); roll(now);
    ++window.received; window.live = live;
    const auto delta = sequence - seq;
    if (live && haveSeq && delta > 1 && delta < 0x80000000U) window.missing += delta - 1;
    seq = sequence; haveSeq = true;
    if (live) {
        const auto sample=legacy.observe(sequence,rtp);
        window.smooth_valid=sample.valid; window.smooth_percent=LegacySmoothness::smoothnessPercent(sample.varianceTicksSquared);
        cadence.observe(sequence,rtp);
        window.received_bytes+=bytes;
        const auto index=now/250000; auto& bucket=bandwidth[index%11];
        if (!bucket.valid || bucket.index!=index) bucket={index,0,true};
        bucket.bytes+=bytes;
        if (first && assembled>=first) { ++window.reassembly_samples; window.reassembly_us+=assembled-first; }
    }
    window.rtt_ms = rtt; window.variance_ms = variance;
    if (host) {
        if (!window.host_frames++ || host < window.host_min) window.host_min = host;
        window.host_max = std::max<uint64_t>(window.host_max,host); window.host_sum += host;
    }
}
void ml_stats_decode(uint64_t now,uint64_t assembled,uint64_t start) {
    ml_stats_gpu_frame(now,assembled,start,now>=start ? now-start : 0,0);
}
void ml_stats_gpu_frame(uint64_t now,uint64_t assembled,uint64_t start,uint64_t decode_us,uint64_t draw_us) {
    std::lock_guard guard(lock); roll(now); ++window.decoded;
    if (assembled && start >= assembled && now >= start && decode_us) {
        ++window.decode_samples; window.decode_us += decode_us; window.decode_queue_us += start-assembled;
    }
    if (draw_us) { ++drawSamples; drawSum += draw_us; }
}
void ml_stats_render(uint64_t now,uint64_t decoded,uint64_t start,uint64_t submit,int accepted,int repair) {
    std::lock_guard guard(lock); roll(now);
    if (!accepted) { ++window.pacing_skips; return; }
    if (repair >= 0) {
        ++sessionRepaints.submitted;
        sessionRepaints.reconstructed += repair == 1;
    }
    if (decoded && decoded<=submit && submit<=now) { window.output_to_submit_us+=submit-decoded; ++window.submit_samples; }
    ++window.rendered; window.after_output_us += now-decoded; window.render_us += now-start;
}
M7RepaintStats ml_stats_repaint() {
    std::lock_guard guard(lock);
    return sessionRepaints;
}
void ml_stats_changed_pixels(uint64_t now,uint32_t changed,uint32_t total) {
    if (!total || changed>total) return;
    std::lock_guard guard(lock);
    const auto tick=now/100000;
    if (pixelBuckets) {
        if (tick<pixelTick || tick-pixelTick>=pixelBuckets) {
            video={};
            std::fill_n(pixelHistory,3000,PixelCounts{});
            pixelTick=tick;
        }
        while (pixelTick<tick) {
            auto& old=pixelHistory[++pixelTick%pixelBuckets];
            video.frames-=old.frames; video.edited-=old.edited;
            video.pixels-=old.pixels; video.changed-=old.changed;
            old={};
        }
    }
    auto add=[&](PixelCounts& v) {
        ++v.frames; v.edited+=changed!=0;
        v.pixels+=total; v.changed+=changed;
    };
    add(video);
    if (pixelBuckets) add(pixelHistory[tick%pixelBuckets]);
    if (now-pixelReport>=5000000) {
        pixelReport=now;
        std::fprintf(stderr,"[judder] GPU changed %llu/%llu frames (%.2f%%), %.4f%% of video pixels\n",
                     (unsigned long long)video.edited,(unsigned long long)video.frames,
                     100.*video.edited/video.frames,100.*video.changed/video.pixels);
    }
}
void ml_stats_append_repaint(char *text,size_t size,const M7RepaintStats *s,int separate_line) {
    if (!s->submitted || !size) return;
    const size_t end = std::strlen(text);
    if (end >= size) return;
    const char *divider = end && text[end-1]!='\n' ? (separate_line ? "\n" : " | ") : "";
    const double percent = 100. * s->reconstructed / s->submitted;
    PixelCounts v;
    { std::lock_guard guard(lock); v=video; }
    char work[88];
    if (v.frames) {
        std::snprintf(work,sizeof work,"Passes %.1f%% | Edited %.1f%% | Pixels changed %.2f%%",
                      percent,100.*v.edited/v.frames,100.*v.changed/v.pixels);
    } else std::snprintf(work,sizeof work,"Shader passes: %.2f%%",percent);
    if (s->score_valid) {
        // Round only the displayed value and avoid a misleading -0.00.
        const double gain = std::abs(s->gain_ppm) < 50 ? 0. : s->gain_ppm / 10000.;
        const char *label=s->score_valid==2 ? "FSR est." : "Motion vs RTP";
        std::snprintf(text+end,size-end,"%s%s %+.2f pp | %s\n",divider,label,gain,work);
    } else {
        std::snprintf(text+end,size-end,"%sFSR %s\n",divider,work);
    }
}
void ml_stats_read(uint64_t now,M7StreamStats *out) {
    std::lock_guard guard(lock); roll(now); *out = completed;
}

void ml_stats_compact(const M7PolicyStats *p,const M7CaptureStats *c,const M7CaptureWindow *window,int32_t flip_delay_us,M7CompactText *out) {
    ml_stats_compact_score(p,nullptr,nullptr,c,window,flip_delay_us,out);
}

void ml_stats_compact_score(const M7PolicyStats *p,const M7PacingScore *score,const M7DisplayHud *displayHud,const M7CaptureStats *c,
                            const M7CaptureWindow *window,int32_t flip_delay_us,M7CompactText *out) {
    *out={};
    if (p->active && !p->goal_ppm) {
        std::snprintf(out->policy,sizeof out->policy,"Fixed-refresh buffer: %.2f ms (automatic)\n", p->applied_us/1000.0);
    } else if (p->active) {
        std::snprintf(out->policy,sizeof out->policy,"%s",PerformanceStats::formatVrr(*p,score,displayHud,flip_delay_us).c_str());
    }
    captureText(*c,window,out->latency,sizeof out->latency);
}

#include "../stream_stats.h"
#include "../detailed_policy_stats.h"
#include "../../../modules/client/qt-vrr/app/streaming/video/timinggraph.h"
#include <cassert>
#include <cmath>
#include <cstring>
#include <initializer_list>

static void checkHostPacingHistory(int32_t playbackHistorySeconds) {
    const int32_t opts[]={1,1000,9950,playbackHistorySeconds,500,1,0};
    constexpr uint64_t start=1000000;
    ml_stats_start(start,opts);
    M7StreamStats stats{};
    uint32_t timestamp=0;
    for (uint32_t frame=0;frame<2200;++frame) {
        const auto now=start+frame*10000ULL;
        ml_stats_input(now,frame,timestamp,1,0,0,0,0,now,now);
        timestamp+=frame<100 ? (frame%2 ? 801 : 999) : 900;
        const auto elapsed=frame+1;
        if (elapsed!=100 && elapsed!=1900 && elapsed!=2200) continue;
        ml_stats_read(now+10000,&stats);
        assert(stats.host_pacing_valid);
        if (elapsed==100) assert(stats.host_pacing_percent<95.0);
        else if (elapsed<=playbackHistorySeconds*100+100) assert(stats.host_pacing_percent<100.0);
        else assert(stats.host_pacing_percent==100.0);
    }
}

static void checkGraphInput() {
    Overlay::TimingGraphHistory history;
    Overlay::TimingGraphInput input{};
    input.submitted=input.sourceTimingValid=input.inputPercentileEnabled=input.producerEligible=true;
    input.netInputRequired=true;
    input.sourceTimeUs=10000; input.submissionUs=12000; input.bufferUs=1000;
    input.inputVrrHeadroomUs=250; input.inputToleranceUs=500;
    input.producerRequiredUs=1001;
    history.record(input);
    input.submissionUs+=10000; input.producerRequiredUs=1000;
    history.record(input);
    Overlay::TimingGraphSnapshot graph{};
    history.copyTo(graph);
    const auto miss=Overlay::bufferGraphSample(graph.points.front());
    assert(miss.producerMissed() && miss.producerUs==1001); // No second allowance.
    assert(Overlay::bufferGraphSample(graph.points.back()).producerAbsorbed());
}

static void checkVrrScore() {
    M7PolicyStats p{};
    p.active=1; p.applied_us=1500; p.extra_us=250; p.goal_ppm=995000; p.tolerance_us=500;
    M7CaptureStats c{};
    M7CompactText t{};
    M7PacingScore score{};
    score.window_us=120000000;
    score.unavoidable=7; // No eligible sample yet: not a perfect pass rate.
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(strstr(t.policy,"Smoothness 0/120s: collecting | Goal: 99.50% | Handoff misses 0/0 | Excl. 7"));
    score.eligible=100; score.failed=2; score.worst_us=8123; score.history_us=12500000;
    score.accepted=115; score.matched=110; score.display=1;
    p.evaluated_us=10000000; p.quality_ppm=995800; // Distinct from the display pass rate.
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,4000,&t);
    assert(strstr(t.policy,"Submit-flip p50: 4.00 ms"));
    assert(strstr(t.policy," | Tol 500 us"));
    assert(strstr(t.policy,"Smoothness 12/120s: 99.58% | Goal: 99.50% | Display misses 2/100 | Excl. 7"));
    DetailedPolicyStats::Snapshot detailed{};
    detailed.vrr=true; detailed.pacing=p; detailed.score=score;
    detailed.bufferUs=p.applied_us; detailed.smoothingUs=p.extra_us;
    const auto text=DetailedPolicyStats::formatVrr(detailed);
    assert(strstr(text.c_str(),"VRR buffer: 1.75 ms") && !strstr(text.c_str(),"Extra delay"));
    assert(strstr(text.c_str(),"Smoothness: 99.58% | Goal: 99.50%"));
    assert(strstr(text.c_str(),"Display: Failed 2/100 eligible | 7 unavoidable excluded"));
    assert(strstr(text.c_str(),"History 12.5/120 s | Tolerance 0.50 ms | Worst error 8.123 ms"));
    assert(strstr(text.c_str(),"Raw misses 9/107 | Display matched 110/115 accepted"));
    assert(!strstr(text.c_str(),"Client timing (CPU)"));
    score.eligible=199; score.failed=1; p.quality_ppm=994999;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(strstr(t.policy,"Smoothness 12/120s: <99.50%"));
    score.eligible=200; p.quality_ppm=995000;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(strstr(t.policy,"Smoothness 12/120s: 99.50%"));
    score.eligible=30000; score.failed=1; score.display=0;
    p.quality_ppm=999967;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(strstr(t.policy,"Smoothness 12/120s: <100%"));
    score.failed=0; p.quality_ppm=1000000;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(strstr(t.policy,"Smoothness 12/120s: 100.00%"));
    score.eligible=score.failed=score.unavoidable=123456;
    score.history_us=score.window_us=300000000;
    p.applied_us=p.extra_us=123450; p.quality_ppm=0; p.tolerance_us=2000;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,123450,&t);
    assert(strstr(t.policy,"Smoothness 300/300s: 0.00%"));
    for (const char* line=t.policy; *line;) {
        const char* end=strchr(line,'\n'); assert(end && end-line<=97); line=end+1;
    }
    p.goal_ppm=0;
    ml_stats_compact_score(&p,&score,nullptr,&c,nullptr,-1,&t);
    assert(!strstr(t.policy,"score") && strstr(t.policy,"Fixed-refresh buffer:"));
}

int main() {
    checkGraphInput();
    checkVrrScore();
    M7PolicyStats p{}; M7CaptureStats c{}; M7StreamStats s{}; M7CompactText t{};
    ml_stats_compact(&p,&c,nullptr,-1,&t);
    assert(!t.policy[0] && !strcmp(t.latency,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms"));
    p.active=1; p.applied_us=1500; p.extra_us=250; p.goal_ppm=995000;
    ml_stats_compact(&p,&c,nullptr,-1,&t);
    assert(!strcmp(t.policy,"VRR buffer: 1.75 ms | Smooth VRR: N/A | Smoothness 5s: N/A\nSmoothness: collecting | Goal: 99.50%\nSubmit-flip p50: N/A | Packet-flip p50: N/A\n"));
    int32_t opts[]={1,1000,9950,120,500,1,0}; ml_stats_start(2000000,opts);
    for (unsigned i=0;i<100;i++) {
        auto now=2000000+10000*i;
        ml_stats_input(now,i,i*900,1,15,4,1,10000,now-150,now);
        ml_stats_decode(now+1000,now,now+300); ml_stats_render(now+2000,now+1000,now+1500,now+1750,1,-1);
    }
    ml_stats_read(3000000,&s);
    assert(s.received==100 && s.received_bytes==1000000 && s.received_mbps==8.0);
    assert(s.reassembly_samples==100 && s.reassembly_us==15000);
    assert(s.output_to_submit_us==75000 && s.submit_samples==100);
    assert(s.host_pacing_valid && s.host_pacing_percent==100.0);
    assert(!ml_stats_repaint().submitted);
    ml_stats_render(3001000,3000000,3000100,3000500,0,1);
    ml_stats_render(3002000,3001000,3001100,3001500,1,0);
    ml_stats_render(3003000,3002000,3002100,3002500,1,1);
    auto repaint = ml_stats_repaint();
    assert(repaint.submitted==2 && repaint.reconstructed==1);
    ml_stats_append_repaint(t.policy,sizeof t.policy,&repaint,0);
    assert(strstr(t.policy,"collecting | Goal: 99.50%\nSubmit-flip p50: N/A | Packet-flip p50: N/A\nFSR Shader passes: 50.00%\n"));
    repaint.score_valid=1; repaint.gain_ppm=-12500;
    char detail[128]="Summary\n";
    ml_stats_append_repaint(detail,sizeof detail,&repaint,1);
    assert(!strcmp(detail,"Summary\nMotion vs RTP -1.25 pp | Shader passes: 50.00%\n"));
    ml_stats_changed_pixels(3000000,10,100);
    ml_stats_changed_pixels(123000000,0,100);
    ml_stats_changed_pixels(123000001,101,100);
    char measured[128]="Buffer\nScore\n";
    ml_stats_append_repaint(measured,sizeof measured,&repaint,0);
    assert(strstr(measured,"Score\nMotion vs RTP -1.25 pp") && strstr(measured,"Edited 0.0% | Pixels changed 0.00%\n"));
    p.evaluated_us=2000000; p.quality_ppm=998700;
    ml_stats_compact(&p,&c,nullptr,-1,&t);
    assert(!strcmp(t.policy,"VRR buffer: 1.75 ms | Smooth VRR: N/A | Smoothness 5s: N/A\nSmoothness: 99.87% | Goal: 99.50%\nSubmit-flip p50: N/A | Packet-flip p50: N/A\n"));
    p.applied_us=8189; p.extra_us=18596; // recovery while the decoder is behind
    ml_stats_compact(&p,&c,nullptr,41,&t);
    assert(!strcmp(t.policy,"VRR buffer: 26.79 ms | Smooth VRR: N/A | Smoothness 5s: N/A\nSmoothness: 99.87% | Goal: 99.50%\nSubmit-flip p50: 0.04 ms | Packet-flip p50: N/A\n"));
    p.applied_us=1500;
    p.goal_ppm=0; ml_stats_compact(&p,&c,nullptr,-1,&t);
    assert(!strcmp(t.policy,"Fixed-refresh buffer: 1.50 ms (automatic)\n"));
    auto latency = [&](uint32_t endpoint, const char* expected, const M7CaptureWindow* window=nullptr) {
        c.endpoint=endpoint; ml_stats_compact(&p,&c,window,-1,&t);
        assert(!strcmp(t.latency,expected));
    };
    c.median_us=20000; c.p95_us=23000; c.uncertainty_us=8044;
    M7CaptureWindow window{17956,22544,18956,31044};
    // V-Sync off / guarded DXGI only brackets the event. A wide p95 interval
    // must not inflate the displayed median margin.
    latency(M7_CAPTURE_PRESENT_WINDOW,"Capture-to-Present: median 20.3 / p95 25.0 / \xC2\xB1" "2.4 ms",&window);
    latency(M7_CAPTURE_PRESENT_WINDOW,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms");
    for (auto ep : {M7_CAPTURE_BOUNDED_REFRESH,M7_CAPTURE_REFRESH_ESTIMATE}) {
        // This provider sample has refresh quantiles of 20/23 ms. Polling
        // later widens the bound; it must never move those point estimates.
        auto bounds=window;
        latency(ep,"Capture-to-Present: median 20.0 / p95 23.0 / \xC2\xB1" "2.6 ms",&bounds);
        bounds.median_high_us+=8000; bounds.p95_high_us+=8000;
        latency(ep,"Capture-to-Present: median 20.0 / p95 23.0 / \xC2\xB1" "10.6 ms",&bounds);
        // Rapid poll just after a refresh: using the midpoint would erase
        // about half of the 8 ms between Present and that refresh.
        bounds={12000,20100,15000,23100};
        latency(ep,"Capture-to-Present: median 20.0 / p95 23.0 / \xC2\xB1" "8.0 ms",&bounds);
        bounds.p95_high_us=22999;  // inconsistent match, not a usable bound
        latency(ep,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms",&bounds);
        latency(ep,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms");
    }
    window={18050,18050,19000,19000};
    latency(M7_CAPTURE_PRESENT_WINDOW,"Capture-to-Present: median 18.1 / p95 19.0 / \xC2\xB1" "0.1 ms",&window);
    window.median_high_us=18049;
    latency(M7_CAPTURE_PRESENT_WINDOW,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms",&window);
    c.median_us=24000; c.p95_us=27000; c.uncertainty_us=201;
    latency(M7_CAPTURE_DISPLAY,"Capture-to-Render: median 24.0 / p95 27.0 / \xC2\xB1" "0.3 ms");
    c.median_us=5900; c.p95_us=6800;
    latency(M7_CAPTURE_MODELED_RENDER,"Capture-to-Render: median 5.9 / p95 6.8 / \xC2\xB1N/A ms");
    latency(M7_CAPTURE_MODELED_PRESENT,"Capture-to-Present: median 5.9 / p95 6.8 / \xC2\xB1N/A ms");
    latency(M7_CAPTURE_SUBMIT,"Capture-to-Submit: median 5.9 / p95 6.8 / \xC2\xB1" "0.3 ms");
    latency(M7_CAPTURE_MODELED_SUBMIT,"Capture-to-Submit: median 5.9 / p95 6.8 / \xC2\xB1N/A ms");
    latency(0,"Capture-to-Present: median N/A / p95 N/A / \xC2\xB1N/A ms");
    ml_stats_start(3000000,opts); ml_stats_read(4000000,&s);
    assert(!ml_stats_repaint().submitted);
    assert(!s.host_pacing_valid && !s.received_bytes && !s.reassembly_samples);
    // Legacy callers still pass six values for VRR off. A wide VRR tolerance
    // must not hide the same host cadence error in fixed mode.
    auto score=[](const int32_t *settings) {
        ml_stats_start(1000000,settings); M7StreamStats out{};
        for (unsigned i=0;i<120;++i) {
            unsigned rtp=i*1500+(i%10==0 ? 90 : 0);
            ml_stats_input(1000000+rtp*100/9,i,rtp,1,0,0,0,0,0,0);
        }
        ml_stats_read(3100000,&out); assert(out.host_pacing_valid); return out.host_pacing_percent;
    };
    int32_t legacy[]={0,4000,9995,300,2000,1};
    assert(score(nullptr)==score(legacy)); legacy[0]=1;
    assert(score(legacy)>score(nullptr));
    checkHostPacingHistory(10);
    checkHostPacingHistory(300);
}

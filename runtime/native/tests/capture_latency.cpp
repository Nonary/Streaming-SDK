#include "../../../modules/client/qt-vrr/app/streaming/video/ffmpeg-renderers/pacer/vrr/bufferstep.h"
// Exercise the real presenter adapter with known capture clocks and independently
// delivered observations. No network round-trip or nominal refresh substitution.
#include "../pacing.h"
#include <cassert>
#include <cstdio>
#include <cstring>
#include <initializer_list>
#include <algorithm>
#include <vector>
static M7CaptureClock mapping{500000,43,7};
static bool online=true;
static int clockRead(uint64_t, M7CaptureClock *out) { *out=mapping; return online; }
static uint64_t hostFor(uint64_t start) { return start-mapping.offset_us; }
static void submit(Policy *p,unsigned id,uint64_t when,uint64_t host,bool accepted=true,bool timed=true) {
    M7FrameMeta m{}; m.tags[0]=id; m.tags[1]=id*1500; m.tags[2]=1; m.capture_host_us=host;
    int latch; ml_pace_plan(p,&m,when-100,when-90,&latch);
    ml_pace_prepared(p,when-90,when-5); ml_pace_commit(p,id,when,accepted,latch,timed?when+100:0);
}
static M7CaptureStats stats(Policy *p,uint64_t now) {
    M7CaptureStats s{}; ml_pace_capture_stats(p,now,&s); return s;
}
static void checkFixedRefresh() {
    constexpr uint64_t base=9000000;
    Policy *p=ml_pace_open(60,120,0,0,1,0,nullptr); assert(p);
    ml_pace_capture_reader(p,clockRead);
    submit(p,1,base,hostFor(base-4500),true,false);
    submit(p,2,base+20000,hostFor(base+13000),true,false);
    submit(p,3,base+40000,hostFor(base+33000),true,false);
    submit(p,4,base+45000,hostFor(base+41000),false,false);
    ml_pace_feedback(p,3,base+39999,13,13,base+50000); // before this Present
    ml_pace_feedback(p,4,base+47000,14,14,base+50000); // rejected Present
    ml_pace_feedback(p,9,base+47000,14,14,base+50000); // no matched ID
    ml_pace_feedback(p,3,base+49000,16,15,base+50000); // projected future refresh
    assert(stats(p,base+50000).endpoint==M7_CAPTURE_SUBMIT);
    ml_pace_feedback(p,1,base+10333,10,11,base+50000); // prior refresh, +2 ms after Present
    ml_pace_feedback(p,2,base+23000,0,UINT32_MAX,base+50000); // next refresh across wrap
    ml_pace_feedback(p,1,base+12000,10,10,base+50000); // duplicate cannot replace estimate
    auto s=stats(p,base+50000);
    assert(s.endpoint==M7_CAPTURE_REFRESH_ESTIMATE && s.eligible==3 && s.displayed==2);
    assert(s.median_us==6500 && s.p95_us==18333 && s.dxgi_queue_us_plus_one==2001);
    s=stats(p,base+2031333);
    assert(s.endpoint==M7_CAPTURE_SUBMIT && !s.dxgi_queue_us_plus_one); // fresh submit, stale refresh
    ml_pace_feedback(p,3,base+47000,15,15,base+150001); // stale at observation
    assert(stats(p,base+150001).displayed==2);
    ml_pace_disjoint(p);
    s=stats(p,base+150002);
    assert(s.endpoint==M7_CAPTURE_SUBMIT && s.eligible==3 && !s.displayed && !s.dxgi_queue_us_plus_one);
    // Old feedback cannot qualify after a disjoint. New frames can supply a
    // queue estimate even when capture timing is not available.
    ml_pace_feedback(p,3,base+47000,15,15,base+150002);
    assert(!stats(p,base+150002).dxgi_queue_us_plus_one);
    ml_pace_reset(p);
    submit(p,5,base+200000,0,true,false);
    ml_pace_feedback(p,5,base+202500,30,30,base+203000);
    s=stats(p,base+203000);
    assert(!s.endpoint && s.dxgi_queue_us_plus_one==2501);
    ml_pace_close(p);

    for (auto mode : {0, 1, 2}) { // old backend, synchronized adaptive DXGI, scheduled Composition
        p=ml_pace_open(60,120,mode==1,mode==2,mode!=0,mode ? M7_ACCEPTS_DXGI_PRESENT_WINDOW : 0,nullptr); assert(p);
        ml_pace_capture_reader(p,clockRead);
        submit(p,1,base,hostFor(base-4000),true,mode==2);
        ml_pace_feedback(p,1,base+2000,10,10,base+3000);
        s=stats(p,base+3000);
        assert(s.endpoint==M7_CAPTURE_SUBMIT && !s.dxgi_queue_us_plus_one);
        ml_pace_close(p);
    }
}
// A late poll widens its own frame's upper bound, not the median's lower
// bound. Use different orderings for the three distributions.
static void checkAsymmetricWindow() {
    constexpr uint64_t t=20000000;
    Policy *p=ml_pace_open(120,120,0,0,1,M7_ACCEPTS_CAPTURE_BOUNDS,nullptr); assert(p);
    ml_pace_capture_reader(p,clockRead);
    submit(p,1,t,hostFor(t-18000),true,false);
    ml_pace_feedback(p,1,t+2000,10,10,t+4000);
    submit(p,2,t+30000,hostFor(t+11000),true,false);
    ml_pace_feedback(p,2,t+31000,11,11,t+33500);
    submit(p,3,t+60000,hostFor(t+43000),true,false);
    ml_pace_feedback(p,3,t+66000,12,12,t+74000);
    submit(p,4,t+80000,hostFor(t+79000),true,false); // unmatched, not part of either bound
    M7CaptureStats s{}; M7CaptureWindow window{};
    assert(ml_pace_capture_stats_with_window(p,t+81000,&s,&window));
    assert(s.endpoint==M7_CAPTURE_BOUNDED_REFRESH && s.eligible==4 && s.displayed==3);
    assert(s.median_us==20000 && s.p95_us==23000 && s.uncertainty_us==8044);
    assert(window.median_low_us==17956 && window.median_high_us==22544);
    assert(window.p95_low_us==18956 && window.p95_high_us==31044);
    ml_pace_disjoint(p);
    assert(!ml_pace_capture_stats_with_window(p,t+81001,&s,&window));
    assert(s.endpoint==M7_CAPTURE_SUBMIT && !window.median_high_us);
    ml_pace_close(p);
}
// An unsynchronized present is not tied to vblank. Only its exact DXGI ID
// brackets the event, even if feedback skips an ID or arrives much later.
static void checkPresentWindow() {
    constexpr uint64_t t=10000000;
    for (int adaptive : {0,1}) {
        Policy *p=ml_pace_open(60,120,adaptive,0,0,M7_ACCEPTS_DXGI_PRESENT_WINDOW,nullptr); assert(p);
        ml_pace_capture_reader(p,clockRead);
        submit(p,1,t,hostFor(t-4800),true,false);
        submit(p,2,t+500,hostFor(t-5000),true,false); // never reported by DXGI
        submit(p,3,t+600,hostFor(t-5300),false,false); // Present rejected
        ml_pace_feedback(p,3,t,100,100,t+700);
        ml_pace_feedback(p,1,t-1,100,100,t-1); // observed before entry
        ml_pace_feedback(p,1,t+2000,100,100,t+1000); // invalid QPC
        assert(stats(p,t+1000).endpoint==M7_CAPTURE_SUBMIT);
        // A pre-submit refresh is normal. Do not add a refresh or require the
        // scheduler reference to lie in this window. Preserve odd-us width.
        ml_pace_feedback(p,1,t-3200,99,100,t+1001);
        ml_pace_feedback(p,1,t+1200,100,100,t+1400); // duplicate
        submit(p,4,t+14000,hostFor(t+6000),true,false);
        ml_pace_feedback(p,4,t+16000,100,100,t+20000);
        auto s=stats(p,t+20000);
        assert(s.endpoint==M7_CAPTURE_PRESENT_WINDOW && s.eligible==3 && s.displayed==2);
        assert(s.median_us==5301 && s.p95_us==11000 && s.uncertainty_us==3044);
        assert(s.dxgi_queue_us_plus_one==502);
        ml_pace_feedback(p,2,t+110000,101,101,t+110000); // too late to use
        assert(stats(p,t+110000).displayed==2);
        s=stats(p,t+2017000); // window endpoints no longer fresh
        assert(s.endpoint==M7_CAPTURE_SUBMIT && !s.dxgi_queue_us_plus_one);
        ml_pace_disjoint(p);
        assert(!stats(p,t+20001).displayed && !stats(p,t+20001).dxgi_queue_us_plus_one);
        ml_pace_reset(p);
        // Overwriting a ring slot cannot turn the old ID into a match. The
        // modeled component works without host clocks or a nominal period.
        submit(p,5,t+200000,0,true,false);
        submit(p,69,t+201000,0,true,false);
        ml_pace_feedback(p,5,t+200500,100,100,t+201000);
        assert(!stats(p,t+201000).dxgi_queue_us_plus_one);
        ml_pace_feedback(p,69,t+200500,100,100,t+201400);
        s=stats(p,t+201400);
        assert(!s.endpoint && s.dxgi_queue_us_plus_one==201);
        ml_pace_close(p);
    }
}
static void checkProposedCapture() {
    Policy *p=ml_pace_open(60,120,1,1,1,M7_ACCEPTS_CAPTURE_BOUNDS,nullptr);
    assert(p); ml_pace_capture_reader(p,clockRead);
    for (bool modeled : {false,true}) {
        ml_pace_reset(p);
        uint64_t target=0;
        for (unsigned i=1;i<=20;++i) {
            target=12000000+i*16667;
            M7FrameMeta m{{i,i*1500,1,0},target-3000,target-2500,target-2000};
            if (modeled) m.modeled_lead_us=2000;
            else m.capture_host_us=hostFor(target-5000);
            uint32_t flags=M7_TIMING_CADENCE;
            if (i%2) flags |= M7_TIMING_RECONSTRUCTED;
            M7TimingProposalV1 proposal{sizeof(proposal),flags,target,16667,i*1500+90};
            int latch;
            assert(ml_pace_plan_with_proposal(p,&m,target-1500,target-1400,&latch,&proposal)==target);
            ml_pace_prepared(p,target-1400,target-1200);
            ml_pace_commit(p,i,target-1000,1,latch,target);
            ml_pace_displayed(p,i,target,target+50);
        }
        auto s=stats(p,target+100);
        assert(s.eligible==10 && s.displayed==10 && s.median_us==5000);
        assert(s.endpoint==(modeled ? M7_CAPTURE_MODELED_RENDER : M7_CAPTURE_DISPLAY));
    }
    ml_pace_close(p);
}
static void checkUnifiedCapture() {
    constexpr uint64_t t=12000000;
    // Fixed V-Sync, fixed immediate, guarded VRR, fixed ULLM, and VRR Composition.
    for (unsigned mode=0;mode<5;++mode) {
        const bool comp=mode>=3;
        const bool adaptive=mode==2 || mode==4;
        Policy *p=ml_pace_open(60,120,adaptive,comp,mode!=1,
            M7_ACCEPTS_DXGI_PRESENT_WINDOW|M7_ACCEPTS_CAPTURE_BOUNDS|
            (mode==3 ? M7_FIXED_ONE_PENDING : 0),nullptr);
        assert(p); ml_pace_capture_reader(p,clockRead);
        for (unsigned model=0;model<2;++model) {
            ml_pace_reset(p);
            for (unsigned i=0;i<20;++i) {
                uint64_t submit=t+i*20000, delay=1000+i*100;
                M7FrameMeta m{}; m.tags[0]=i+1; m.tags[1]=i*1500; m.tags[2]=1;
                if (model) { m.receive_us=submit-1500; m.modeled_lead_us=3500; }
                else m.capture_host_us=hostFor(submit-5000);
                int latch; ml_pace_plan(p,&m,submit-100,submit-90,&latch);
                ml_pace_commit(p,i+1,submit,1,latch,comp?submit:0);
                if (comp) ml_pace_displayed(p,i+1,submit+delay,submit+2*delay);
                else ml_pace_feedback(p,i+1,submit+delay,7,7,submit+2*delay);
            }
            auto s=stats(p,t+400000);
            assert(s.eligible==20 && s.displayed==20 && s.median_us==6900 && s.p95_us==7800);
            auto ep=comp?M7_CAPTURE_DISPLAY:mode==0?M7_CAPTURE_BOUNDED_REFRESH:M7_CAPTURE_PRESENT_WINDOW;
            if (model) ep=comp?M7_CAPTURE_MODELED_RENDER:M7_CAPTURE_MODELED_PRESENT;
            assert(s.endpoint==ep);
            if (!model) assert(s.uncertainty_us==(comp?44:2944));
            M7CaptureWindow window{};
            assert(bool(ml_pace_capture_stats_with_window(p,t+400000,&s,&window))==(!comp && !model));
            if (!comp && !model) {
                assert(window.median_low_us==4956 && window.median_high_us==8844);
                assert(window.p95_low_us==4956 && window.p95_high_us==10644);
            } else assert(!window.median_high_us);
            s=stats(p,t+2400000);
            assert(s.endpoint==(model?M7_CAPTURE_MODELED_SUBMIT:M7_CAPTURE_SUBMIT));
        }
        ml_pace_reset(p); assert(!stats(p,t+400000).endpoint); ml_pace_close(p);
    }
}
// Replay identical arrivals with two input allowances. A near-refresh
// stream can trade recovery for adaptive delay. Verify the HUD against the
// actual simulated flips independently of either controller component.
static void checkAcceptedReserve() {
    const int32_t settings[]{1,1000,9950,120,500,0};
    Policy *p=ml_pace_open(60,120,1,1,1,0,settings);
    assert(p);
    // Build a real reserve and verify deadline overrides debit extra delay
    // before the input reserve, while effective_plan tracks marginal delay.
    constexpr unsigned warm = 30;
    M7PolicyStats previous{};
    for (unsigned i=1;i<=warm+7;++i) {
        const uint64_t t=5000000+i*1000000ULL/60+(i==5 ? 6500 : 0);
        M7FrameMeta m{{i,i*1500,1,0},t-1500,t-900,t-800};
        int latch=0;
        const auto target=ml_pace_plan(p,&m,t,t+10,&latch);
        ml_pace_prepared(p,t+10,t+310);
        M7PolicyStats planned{};
        ml_pace_snapshot(p,t+310,&planned,nullptr,0);
        // Remove 3 ms from the reserve, then add 1.5 ms of extra delay so the
        // next frame carries recovery phase, then debit 500 us from extra first.
        const auto slot=i==warm+4 ? target-3000 : i==warm+5 ? target+1500 : i==warm+6 ? target-500 : target;
        ml_pace_commit(p,i,t+350,i!=warm+7,latch,slot);
        M7PolicyStats actual{};
        char details[1024]{}, label[64]{};
        ml_pace_snapshot(p,t+350,&actual,details,sizeof details);
        auto effective=actual;
        ml_pace_effective_plan(p,&effective);
        snprintf(label,sizeof label,"VRR buffer: %.2f ms",(effective.applied_us+effective.extra_us)/1000.);
        assert(strstr(details,label));
        if (i<=warm) continue;
        if (i==warm+7) { // A rejected submission cannot replace the last accepted plan.
            assert(effective.applied_us==previous.applied_us && effective.extra_us==previous.extra_us);
            break;
        }
        M7GraphFrame point{};
        assert(ml_pace_points(p,t+350,&point,1)==1 && point.frame==i);
        assert(point.buffer_us==actual.applied_us && point.extra_us==actual.extra_us);
        assert(effective.applied_us>0 && effective.applied_us<=actual.applied_us);
        assert(effective.applied_us+effective.extra_us<=slot-(t+310));
        if (i==warm+4) {
            assert(!planned.extra_us && planned.applied_us>3000);
            assert(!actual.extra_us && actual.applied_us+3000==planned.applied_us);
            assert(effective.applied_us+3001>=previous.applied_us && effective.applied_us+2999<=previous.applied_us);
        } else if (i==warm+5) {
            assert(actual.applied_us==planned.applied_us && actual.extra_us>=1500 && actual.extra_us<=1501);
            assert(effective.extra_us==actual.extra_us);
        } else if (i==warm+6) {
            assert(planned.extra_us>=500 && actual.extra_us==planned.extra_us-500);
            assert(actual.applied_us==planned.applied_us);
        }
        previous=effective;
    }
    ml_pace_reset(p);
    M7PolicyStats cleared{};
    ml_pace_effective_plan(p,&cleared);
    assert(!cleared.applied_us && !cleared.extra_us);
    ml_pace_close(p);
}
static void checkAdaptiveLatency() {
    using Us = uint64_t;
    struct Frame { Us submit, latency, adaptive, extra, target, budget, requested, interval; };
    std::vector<Frame> baseline;
    Us baselineError=0;
    auto run=[&](int allowance, int tail) {
        const int32_t settings[]{1,allowance,9995,120,500,1};
        Policy *p=ml_pace_open(116,120,1,1,1,0,settings);
        assert(p);
        ml_pace_capture_reader(p,clockRead);
        Us assembled=0, next=0, flip=0;
        std::vector<Frame> frames;
        for (unsigned i=1;i<=116*25;++i) {
            const Us capture=10000000+Us(i)*1000000/116;
            const Us stall=i<=116*18 ? 12000 : tail;
            assembled=std::max(assembled+1,capture+4000+(i%15==2 ? stall : 0));
            const Us start=std::max(assembled+80,next), decoded=start+4700, ready=decoded+300;
            M7FrameMeta m{{i,i*90000/116,1,0},capture+800,assembled,start,0,0,hostFor(capture)};
            int latch=0;
            const Us target=ml_pace_plan(p,&m,decoded,decoded+10,&latch);
            ml_pace_prepared(p,decoded,ready);
            const Us sent=std::max({ready,target-std::min<Us>(target,1600),flip})+30;
            ml_pace_commit(p,i,sent,1,latch,std::max(target,sent));
            next=sent+100;
            const Us last=flip;
            flip=std::max({flip+8333,sent+1000,target});
            ml_pace_displayed(p,i,flip,flip+10);
            M7PolicyStats plan{};
            ml_pace_snapshot(p,flip+10,&plan,nullptr,0);
            const Us budget=plan.applied_us;
            ml_pace_effective_plan(p,&plan);
            assert(plan.applied_us<=budget);
            frames.push_back({sent,flip-capture,plan.applied_us,plan.extra_us,target,budget,plan.requested_us,flip-last});
        }
        if (tail!=12000) {
            // The old cap was pinned for 18s. If delivery clears there is
            // no reason to carry it forward; if smaller stalls persist the
            // display floor drains and useful protection must come back.
            assert(!frames[116*17].budget && !frames[116*17].requested);
            Us age=0;
            for (unsigned i=116*19;i<116*21;++i) {
                age+=frames[i].latency;
                if (!tail) {
                    assert(!frames[i].budget && !frames[i].requested);
                    assert(frames[i].interval>=8121 && frames[i].interval<=9121);
                }
            }
            if (!tail) assert(age<11000*232);
            else {
                const Us cap = Us(allowance)*1000000/116000;
                const Us useful = std::min(cap, Us(tail)-500);
                assert(frames.back().budget+20>=useful && frames.back().budget<=useful+20);
            }
            printf("116/120 allowance %d, tail %d us, mean age 19-21s %.1f us, final budget %llu us\n",
                   allowance,tail,age/232.,(unsigned long long)frames.back().budget);
            ml_pace_close(p);
            return;
        }
        const Us now=flip+10;
        std::vector<Us> latency, adaptive, extra;
        Us error=0;
        for (const auto& f:frames) {
            if (now-f.submit>=5000000) continue;
            error+=std::max(f.interval,Us(8621))-std::min(f.interval,Us(8621));
            if (allowance==250) baseline.push_back(f);
            if (allowance==500) {
                // Verify the standing request and the actuator, not just
                // the per-frame attribution in the compact overlay.
                const auto& prior=baseline.at(latency.size());
                assert(prior.target==f.target && prior.submit==f.submit && prior.latency==f.latency);
                assert(!prior.adaptive && !f.adaptive && prior.extra==f.extra);
                assert(!prior.budget && !prior.requested && !f.budget && !f.requested);
            }
            latency.push_back(f.latency);
            adaptive.push_back(f.adaptive);
            extra.push_back(f.extra);
        }
        assert(latency.size()==580);
        if (allowance==250) baselineError=error;
        if (allowance==2000) {
            // With enough headroom the same stalls really can be smoothed.
            assert(frames.back().budget && error<baselineError);
        }
        auto median=[](std::vector<Us>& v) {
            std::sort(v.begin(),v.end());
            return v[(v.size()-1)/2];
        };
        const auto s=stats(p,now);
        assert(s.endpoint==M7_CAPTURE_DISPLAY && s.displayed==latency.size());
        assert(s.median_us==median(latency));
        assert(s.p95_us==latency[(latency.size()*95+99)/100-1]);
        printf("116/120 allowance %d, %zu flips, medians (us) adaptive %llu extra %llu capture-to-render %llu\n",
            allowance,latency.size(),(unsigned long long)median(adaptive),
            (unsigned long long)median(extra),(unsigned long long)s.median_us);
        ml_pace_close(p);
    };
    for (int allowance : {250,500,2000}) run(allowance,12000);
    for (int allowance : {250,500}) {
        run(allowance,0);
        run(allowance,4000);
    }
}
static void checkPresentationDelay() {
    for (unsigned hold : {0u, 10000u}) {
        Policy *p=ml_pace_open(116,120,1,1,1,0,nullptr);
        assert(p);
        ml_pace_capture_reader(p,clockRead);
        for (unsigned i=1;i<=116;++i) {
            const uint64_t start=7000000+i*8620;
            submit(p,i,start+8500+hold,hostFor(start));
            ml_pace_displayed(p,i,start+12500+hold,start+12600+hold);
        }
        const auto s=stats(p,8030000);
        assert(s.endpoint==M7_CAPTURE_DISPLAY && s.displayed==116);
        assert(s.median_us==12500+hold && s.p95_us==12500+hold);
        ml_pace_close(p);
    }
}
static void checkBufferStep() {
    using Vrr13::limitBufferStep;
    // Last slot 100 ms, preceding interval 10 ms, 2 ms total reserve.
    // The source moves by +/-300 us, leaving just 200 us in that direction.
    assert(limitBufferStep(110300,2000,0,900,2000,100000,10000,500)==200);
    assert(limitBufferStep(108700,1000,0,100,2000,100000,10000,500)==800);
    // A reversal from +300 to -300 would spend 600 us of interval change.
    assert(limitBufferStep(109000,1000,0,700,2000,100000,10300,500)==800);
    // Simultaneous smoothing and recovery release must share one allowance.
    assert(limitBufferStep(107399,8189,65,1988,10855,100000,10000,500)==2101);
    // Opposing host motion may absorb a step, but never authorize >T.
    assert(limitBufferStep(109700,2000,0,900,2000,100000,10000,500)==500);
    assert(limitBufferStep(110500,2000,0,900,2000,100000,10000,500)==0);
    // Do not chase a source stall by inventing additional delay.
    assert(limitBufferStep(130000,2000,0,0,2000,100000,10000,500)==0);
}

int main() {
    checkBufferStep();
    checkPresentationDelay();
    checkAcceptedReserve();
    checkAdaptiveLatency();
    M7CaptureClock c{};
    assert(m7_capture_correlate(4700000,1700000,4700005,-2800000,19,10,&c));
    assert(c.offset_us==200002 && c.uncertainty_us==24 && c.generation==10);
    assert(!m7_capture_correlate(1000,1000,1101,0,12,0,&c));
    assert(!m7_capture_correlate(1000,1000,999,0,12,0,&c));
    assert(!m7_capture_correlate(1000,1,1000,INT64_MAX,12,0,&c));
    assert(!m7_capture_correlate(1,1000,1,INT64_MIN,12,0,&c));
    assert(!m7_capture_correlate(1000,1,1000,0,UINT64_MAX,0,&c));
    for (int timed=0;timed<=1;timed++) {
        Policy *p=ml_pace_open(60,120,timed,timed,1,0,nullptr); assert(p);
        ml_pace_capture_reader(p,clockRead);
        constexpr uint64_t base=7000000;
        submit(p,1,base,0,true,timed); assert(!stats(p,base).endpoint);
        submit(p,2,base+100,hostFor(base+200),true,timed); // negative latency
        submit(p,3,base+200,hostFor(base-6000000),true,timed); // impossibly old
        assert(!stats(p,base+200).endpoint);
        uint64_t last=0;
        for(unsigned i=0;i<20;i++) {
            last=base+(i+1)*20000;
            submit(p,4+i,last,hostFor(last-5000-i*100),true,timed);
        }
        submit(p,24,last+100,hostFor(last-6900),true,timed); // duplicate capture
        submit(p,25,last+200,hostFor(last-3000),false,timed); // rejected Present
        ml_pace_feedback(p,99,last+300,30,30,last+300); // unmatched refresh reference
        ml_pace_displayed(p,99,last+200,last+400); // unknown ID
        auto s=stats(p,last+400);
        assert(s.endpoint==1 && s.eligible==20 && !s.displayed && s.median_us==5900 && s.p95_us==6800 && s.uncertainty_us==43);
        if(timed) {
            for(unsigned i=0;i<20;i+=2) {
                const auto display=base+(i+1)*20000+2700;
                ml_pace_displayed(p,4+i,display,last+3000); // delayed, matched to its own frame
            }
            s=stats(p,last+3000);
            assert(s.endpoint==2 && s.eligible==20 && s.displayed==10 && s.median_us==8500 && s.p95_us==9500 && s.uncertainty_us==44);
            assert(stats(p,last+2003000).endpoint==1); // stale display -> submit only
        }
        assert(!stats(p,last+5000000).endpoint);
        submit(p,26,last+10000,hostFor(last+1000),true,timed);
        ++mapping.generation; assert(!stats(p,last+10001).endpoint);
        submit(p,27,last+20000,hostFor(last+15000),true,timed);
        assert(stats(p,last+20001).eligible==1);
        online=false; assert(!stats(p,last+20002).endpoint);
        online=true; assert(!stats(p,last+20003).endpoint);
        ml_pace_reset(p); ml_pace_close(p);
    }
    checkFixedRefresh();
    checkAsymmetricWindow();
    checkPresentWindow();
    checkUnifiedCapture();
    checkProposedCapture();
    puts("capture latency: submit 5.9/6.8 ms; matched display 8.5/9.5 ms, 10/20 coverage; fixed DXGI estimates 6.5/18.333 ms, 2/3 coverage; V-Sync off 5.301/11.000 ms with 3.044 ms bound, 2/3 coverage; stale/invalid clocks rejected");
}

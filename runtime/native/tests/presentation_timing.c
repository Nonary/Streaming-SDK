// Build on any C11 host. The exact aggregation code is shared with Windows.
#include "../presentation_timing.h"
#include "../dxgi_refresh_estimate.h"
#include "../windows_present_mode.h"
#include <assert.h>

static void check_vrr_handoff(void) {
  PresentationTiming t={0};
  t.fixed.period_us=8333;
  const uint64_t period=8620;
  uint64_t now=1000000;
  // Two early flips, followed by one within tolerance, do not qualify.
  for (unsigned i=0;i<6;i++) {
    assert(!m7_vrr_wait_us(&t,now+6500,now,period,0));
    now+=period;
    m7_vrr_observe_flip(&t,now+(i==2 ? m7_vrr_submission_lead_us(t.fixed.period_us)/16 : 3000),now);
    timing_interval(&t.flip,&t.last_flip,now);
  }
  assert(m7_vrr_wait_us(&t,now+6500,now,period,0)==4900);
  assert(!m7_vrr_wait_us(&t,now+1600,now,period,0));
  assert(!m7_vrr_wait_us(&t,now-1,now,period,0));
  assert(!m7_vrr_wait_us(&t,now+40001,now,period,0));
  // A buffer deeper than one frame reaches the panel. Time already queued
  // before decode is part of the absolute target, never a separate cap:
  // a one-period cap released this picture 12.3 ms early.
  assert(m7_vrr_wait_us(&t,now+20000,now,period,2500)==18400);
  assert(m7_vrr_wait_us(&t,now+6500,now,period,period)==4900);
  assert(m7_vrr_wait_us(&t,now+30000,now,period,1000)==28400);
  // The first original at 60 FPS still needs its full hold on a 116 FPS
  // stream. Only the first-packet age limit bounds a repair hold.
  t.source.gaps[3] = 1500;
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,1800,now-7400,0)==12500);
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,6500,now-10000,0)==12500);
  assert(m7_vrr_repair_wait_us(&t,now+15600,now,period,0,8500,now-11000,0)==12400);
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,6500,0,0)==12500);
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,16666,now-20000,0)==3400);
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,1800,now-20000,0)==3400);
  assert(!m7_vrr_repair_wait_us(&t,now+14100,now,period,0,1800,now-60000,0));
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,10000,1800,now-7400,0)==12500);
  // The hold must actually intersect this frame's queue. Never charge
  // time before reassembly, after submit, or after the scheduled wake.
  M7RepairHold hold = {now-12000, now-3000};
  assert(!m7_repair_overlap_us(hold, now-3000, now));
  assert(!m7_repair_overlap_us(hold, 0, now));
  assert(m7_repair_overlap_us(hold, now-14000, now-5000) == 7000);
  uint64_t overlap = m7_repair_overlap_us(hold, now-10000, now-1500);
  assert(overlap == 7000);
  assert(m7_vrr_repair_wait_us(&t,now+15600,now,period,0,8500,now-11000,overlap)==12400);
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,16666,now-20000,overlap)==3400);
  t.source.gaps[3] = 5400;
  assert(m7_vrr_repair_wait_us(&t,now+14100,now,period,0,1800,now-7400,0)==12500);
  // Success must not immediately turn the protection off.
  now+=period;
  m7_vrr_observe_flip(&t,now,now);
  timing_interval(&t.flip,&t.last_flip,now);
  assert(m7_vrr_wait_us(&t,now+6500,now,period,0)==4900);
  now+=250000;
  assert(!m7_vrr_wait_us(&t,now+6500,now,period,0));
  m7_vrr_observe_flip(&t,now+3000,now);
  timing_interval(&t.flip,&t.last_flip,now);
  assert(!m7_vrr_wait_us(&t,now+6500,now,period,0));
}

static void check_repair_release(void) {
  PresentationTiming t={0};
  t.fixed.period_us=8333;
  t.early_after_hold=1;
  t.early_flips=M7_EARLY_FLIPS;
  t.last_flip=1000000;
  t.last_submit=t.last_flip-1300;
  t.fixed.latest=t.fixed.matched=130;
  uint64_t now=t.last_flip+9000;
  for (unsigned i=0;i<4;++i) {
    uint64_t id=t.fixed.latest-i;
    t.fixed.frames[id%HUD_N]=(M7FixedFrame){.frame=id,.display=t.last_flip-12000*i};
  }
  // No change at the established rate. A long gap can recover up to
  // one submission lead but never delay a picture.
  assert(m7_vrr_repair_release_us(&t,now,3000)==3000);
  assert(m7_vrr_repair_release_us(&t,now,7000)==5666);
  assert(m7_vrr_repair_release_us(&t,now,8500)==6900);
  assert(!m7_vrr_repair_release_us(&t,now+7000,120));
  assert(m7_vrr_repair_release_us(&t,now,16000)==16000);
  t.early_after_hold=0;
  assert(m7_vrr_repair_release_us(&t,now,7000)==7000);
  t.early_after_hold=1;
  --t.fixed.matched;
  assert(m7_vrr_repair_release_us(&t,now,7000)==7000);
  ++t.fixed.matched;
  t.fixed.frames[128%HUD_N].display=0;
  assert(m7_vrr_repair_release_us(&t,now,7000)==7000);
  for (unsigned i=1;i<4;++i)
    t.fixed.frames[(130-i)%HUD_N].display=t.last_flip-i*16667;
  assert(m7_vrr_repair_release_us(&t,now,7000)==7000);
}

static void check_vrr_fine_wait(void) {
  PresentationTiming t={0};
  t.fixed.period_us=8333;
  t.last_flip=1000000;
  const uint64_t target=t.last_flip+8621;
  // Finish inside the qualified hold. Never extend a short or denied wait.
  assert(!m7_vrr_fine_wait_us(&t,target,0));
  assert(m7_vrr_fine_wait_us(&t,target,150)==150);
  assert(m7_vrr_fine_wait_us(&t,target,3000)==500);
  t.early_after_hold=1;
  assert(m7_vrr_fine_wait_us(&t,target,700)==700);
  assert(m7_vrr_fine_wait_us(&t,target,3000)==833);
  t.fixed.period_us=16667;
  assert(m7_vrr_fine_wait_us(&t,target,3000)==1000);
  t.fixed.period_us=8333;
  t.early_after_hold=0;
  assert(!m7_vrr_fine_wait_us(&t,target+8621,3000));
  assert(!m7_vrr_slot_fine_wait_us(&t,target+8621,0,1));
  assert(m7_vrr_slot_fine_wait_us(&t,target+8621,170,1)==170);
  assert(m7_vrr_slot_fine_wait_us(&t,target+8621,3000,1)==500);
  uint32_t tags[4]={1,0,1,0};
  m7_vrr_observe_source(&t.source,tags);
  for (int i=0;i<8;++i) {
    ++tags[0];
    tags[1]+=776;
    m7_vrr_observe_source(&t.source,tags);
    assert(m7_vrr_fine_wait_us(&t,target+8621,3000)==500);
  }
  ++tags[0];
  tags[1]+=1500;
  m7_vrr_observe_source(&t.source,tags);
  assert(!m7_vrr_fine_wait_us(&t,target+8621,3000));
  t.fixed.period_us=4166;
  assert(m7_vrr_fine_wait_us(&t,t.last_flip+4444,3000)==4166/16);
}

static void check_vrr_early_after_hold(void) {
  PresentationTiming t={0};
  t.fixed.period_us=8333;
  t.early_flips=M7_EARLY_FLIPS;
  t.last_submit=1000000;
  t.last_flip=993000;
  uint32_t tags[4]={1,0,1,0};
  m7_vrr_observe_source(&t.source,tags);
  ++tags[0];
  tags[1]+=776;
  m7_vrr_observe_source(&t.source,tags);
  const uint64_t now=t.last_submit+8200, target=t.last_submit+10000;
  // An already qualified path which respects the target keeps full lead.
  m7_vrr_observe_flip(&t,1001500,1001500);
  t.last_flip=1001500;
  assert(m7_vrr_wait_us(&t,target,now,8620,0)==200);
  m7_vrr_observe_flip(&t,1002000,1001700);
  t.last_flip=1001700;
  assert(m7_vrr_wait_us(&t,target,now,8620,0)==420);
  // Spend at most the 287 us margin, even on a tight handoff. The
  // native-rate request, slow source and stale reset still win.
  // Queued time is part of the target and changes nothing here.
  assert(m7_vrr_wait_us(&t,now+1500,now,8620,0)==187);
  assert(!m7_vrr_wait_us(&t,now+1313,now,8620,0));
  assert(m7_vrr_wait_us(&t,target,now,8620,8500)==420);
  assert(m7_vrr_wait_us(&t,target,now,8333,0)==200);
  // Matched uploads of 1400, 1400 and 1700 us. Only the latest
  // pair may adjust spacing, at most 35 us in either direction.
  for (unsigned i=1; i<=3; ++i) {
    uint64_t submitted=t.last_submit-(3-i)*8620;
    m7_fixed_submit(&t.fixed,i,i,submitted-500,submitted,0);
    assert(m7_fixed_match(&t.fixed,i,i,submitted+(i==3 ? 1700 : 1400),now));
  }
  assert(m7_vrr_wait_us(&t,target,now,8620,0)==455);
  m7_fixed_submit(&t.fixed,4,4,now-100,now,0);
  assert(m7_vrr_wait_us(&t,target,now,8620,0)==420);
  // The newest flip is outstanding. One short sender interval can use
  // its measured shortfall, for at most four consecutive observations.
  PresentationTiming delayed=t;
  for (unsigned i=0; i<4; ++i) delayed.source.gaps[i]=776;
  assert(m7_vrr_wait_us(&delayed,now+1500,now,8620,0)==187);
  delayed.source.gaps[0]=747; // 8300 us, 33 us below the panel period
  assert(m7_vrr_wait_us(&delayed,now+1500,now,8620,0)==220);
  delayed.source.gaps[0]=738;
  assert(m7_vrr_wait_us(&delayed,now+1500,now,8620,0)==300);
  delayed.fixed.matched=delayed.fixed.latest;
  assert(m7_vrr_wait_us(&delayed,now+1500,now,8620,0)==187);
  t.last_submit=now;
  t.last_flip=now+1100;
  assert(m7_fixed_match(&t.fixed,4,4,t.last_flip,now+2000));
  assert(m7_vrr_wait_us(&t,now+10000,now+8200,8620,0)==385);
  // A 40 us increase moves the release once by 10 us. A steady cost
  // or a missing intermediate flip cannot keep shifting the clock.
  for (unsigned i=5; i<=8; ++i) {
    t.last_submit+=8620;
    m7_fixed_submit(&t.fixed,i,i,t.last_submit-100,t.last_submit,0);
    if (i==7) continue;
    t.last_flip=t.last_submit+(i==8 ? 1250 : 1140);
    assert(m7_fixed_match(&t.fixed,i,i,t.last_flip,t.last_submit+2000));
    assert(m7_vrr_early_spacing_us(&t,8620,287)==(i==5 ? 8630 : 8620));
  }
  ++tags[0];
  tags[1]+=1500;
  m7_vrr_observe_source(&t.source,tags);
  assert(m7_vrr_wait_us(&t,t.last_submit+10000,t.last_submit+8200,8620,0)==200);
  m7_vrr_observe_flip(&t,1300000,1298000);
  assert(!t.early_after_hold && t.early_flips==1);
  // The same 1.6 ms lead applies at 60 Hz. A 200 us error still
  // consumes most of the 59/60 Hz margin on that output.
  t.fixed.period_us=16667;
  t.last_flip=1300000;
  t.early_flips=M7_EARLY_FLIPS;
  m7_vrr_observe_flip(&t,1317000,1316900);
  assert(!t.early_after_hold);
  t.last_flip=1316900;
  m7_vrr_observe_flip(&t,1334000,1333800);
  assert(t.early_after_hold);
}

static void check_vrr_slow_source(void) {
  PresentationTiming t={0};
  t.fixed.period_us=8333;
  t.early_flips=M7_EARLY_FLIPS;
  const uint64_t requested=8620, target=1000000;
  uint32_t tags[4]={UINT32_MAX-2,UINT32_MAX-3000,1,0};
  // Alternate 10 and 16 ms of available lead, as on a variable delivery
  // path. Both reach Windows with the same lead from the first frame;
  // neither the requested period nor the source cadence caps the hold.
  for (unsigned i=0; i<12; ++i) {
    uint64_t now=target-(i%2 ? 10000 : 16000);
    t.last_flip=target-16667;
    m7_vrr_observe_source(&t.source,tags);
    uint64_t wait=m7_vrr_wait_us(&t,target,now,requested,500);
    assert(now+wait==target-1600);
    tags[0]++;
    tags[1]+=1500;
  }
  uint64_t now=target-16000;
  assert(m7_vrr_wait_us(&t,target,now,requested,requested)==14400);
  assert(m7_vrr_wait_us(&t,target+10000,now,requested,1000)==24400);
  // A fast frame, a missing picture, an invalid stamp, or a clock reset
  // does not shorten the hold either.
  for (unsigned fault=0; fault<4; ++fault) {
    M7VrrCadence saved=t.source;
    uint32_t bad[4]={tags[0],tags[1],1,0};
    if (fault==0) bad[1]-=725;
    if (fault==1) bad[0]++;
    if (fault==2) bad[2]=0;
    if (fault==3) bad[1]-=2000;
    m7_vrr_observe_source(&t.source,bad);
    assert(m7_vrr_wait_us(&t,target,now,requested,0)==14400);
    t.source=saved;
  }
  // The 40 ms queue horizon and stale feedback still stop any hold.
  assert(!m7_vrr_wait_us(&t,now+M7_VRR_QUEUE_HORIZON_US+1,now,requested,0));
  t.last_flip=now-M7_FLIP_STALE_US;
  assert(!m7_vrr_wait_us(&t,target,now,requested,0));
}

int main(void) {
  check_vrr_handoff();
  check_repair_release();
  check_vrr_fine_wait();
  check_vrr_early_after_hold();
  check_vrr_slow_source();
  PresentationTiming t = {0};
  for (unsigned i=1; i<=150; ++i) {
    timing_interval(&t.flip, &t.last_flip, i*16000);
    timing_record(&t.error, i*16000, (int)i-100);
  }
  M7TimingSnapshot s=m7_snapshot(&t,2400000,M7_PATH_TIMED,60,120,1);
  assert(s.epoch==1 && s.flip.samples==120 && s.flip.p95_us==16000);
  assert(s.error.median_us==-10 && s.error.p95_us==44);
  assert(s.submit.samples==0 && s.prep.samples==0);
  assert(!m7_snapshot(&t,2650000,M7_PATH_TIMED,60,120,1).flip.samples);
  assert(!m7_snapshot(&t,2400000,M7_PATH_GUARDED,60,120,1).flip.samples);
  timing_interval(&t.cpu,&t.last_submit,1000000);
  timing_interval(&t.cpu,&t.last_submit,1016700);
  assert(m7_snapshot(&t,1016800,M7_PATH_OFF,60,120,2).submit.median_us==16700);
  assert(!m7_snapshot(&t,4016800,M7_PATH_OFF,60,120,2).submit.samples);

  assert(m7_present_mode(0,M7_COMPOSITION_CONTROL,1,116,120,0,1,0,1)==M7_COMPOSITION_FIXED);
  assert(m7_present_mode(0,M7_COMPOSITION_CONTROL,1,116,120,0,1,0,0)==M7_DXGI_FIXED);
  M7FixedHistory *h=&t.fixed;
  m7_fixed_submit(h,80,85,810000,811000,0);
  m7_fixed_match(h,80,84,817002,818000);
  assert(!h->frames[80].display);
  m7_fixed_match(h,80,85,817002,818000);
  assert(h->frames[80].display==817002 && h->matched==80);
  assert(!m7_fixed_stats(h,818000).accepted);
  assert(m7_vrr_submit_to_flip(h,817900)==-1); // observation not available yet
  assert(m7_vrr_submit_to_flip(h,818000)==6002);
  m7_fixed_submit(h,81,86,819000,820000,0); // superseded
  m7_fixed_submit(h,82,87,827000,828000,0);
  m7_fixed_match(h,82,87,828100,829000);
  m7_fixed_submit(h,83,88,836000,837000,0);
  m7_fixed_match(h,83,88,839000,840000);
  assert(m7_vrr_submit_to_flip(h,840000)==2000);
  assert(m7_vrr_submit_to_flip(h,1089000)==-1);
  *h=(M7FixedHistory){0};
  h->mode=M7_SYNC_WARMUP; h->period_us=8333;
  m7_fixed_submit(h,1,101,890000,900000,0);
  m7_fixed_match(h,1,101,940000,940100);
  assert(m7_vrr_submit_to_flip(h,940200)==-1);
  assert(m7_snapshot(&t,940200,M7_PATH_TIMED,116,120,1).handoff==1);
  h->mode=M7_SYNC_ULLM;
  m7_fixed_submit(h,2,102,990000,997000,1000000);
  m7_fixed_match(h,2,101,1000000,1000100); // wrong present
  m7_fixed_match(h,3,102,1000000,1000100); // wrong frame
  m7_fixed_match(h,2,102,996999,1000100); // before submit
  m7_fixed_match(h,2,102,1000000,999999); // future
  m7_fixed_match(h,2,102,1000000,1100001); // stale
  assert(!m7_fixed_stats(h,1100100).decoded.samples);
  m7_fixed_match(h,2,102,1000000,1000100);
  m7_fixed_match(h,2,102,1008333,1008500); // duplicate
  // A 116-on-120 cadence gap is on time for this frame's intended refresh.
  m7_fixed_submit(h,3,103,1011000,1014000,1016666);
  m7_fixed_match(h,3,103,1016668,1017000);
  // One actual late flip, one synchronized ASAP and one pending frame.
  m7_fixed_submit(h,4,104,1020000,1021000,1024999);
  m7_fixed_match(h,4,104,1033332,1034000);
  m7_fixed_submit(h,5,105,1035000,1036000,0);
  m7_fixed_match(h,5,105,1041665,1041800);
  m7_fixed_submit(h,6,106,1042000,1044000,1049998);
  s=m7_snapshot(&t,1045000,M7_PATH_TIMED,116,120,1);
  assert(s.handoff==2 && s.fixed.accepted==5 && s.fixed.decoded.samples==4);
  assert(s.fixed.decoded.median_us==6665 && s.fixed.decoded.p95_us==13332);
  assert(s.fixed.submitted.median_us==3000 && s.fixed.submitted.p95_us==12332);
  assert(s.fixed.error.samples==3 && s.fixed.error.median_us==2 && s.fixed.error.p95_us==8333);
  assert(s.fixed.late==1 && !m7_fixed_stats(h,1291665).decoded.samples);
  s.capture.endpoint=M7_CAPTURE_SUBMIT;
  assert(!m7_fixed_latency_ready(&s));
  s.capture.endpoint=M7_CAPTURE_DISPLAY;
  assert(!m7_fixed_latency_ready(&s));
  s.capture.displayed=4;
  assert(m7_fixed_latency_ready(&s));
  s.capture.endpoint=M7_CAPTURE_MODELED_RENDER;
  assert(m7_fixed_latency_ready(&s));
  s.fixed=m7_fixed_stats(h,1291665);
  assert(!m7_fixed_latency_ready(&s)); // stale even if capture history remains
  m7_fixed_submit(h,122,222,1100000,1101000,1103000);
  m7_fixed_match(h,2,102,1103000,1103100); // ring reused
  assert(!h->frames[2].display);
  h->mode=M7_SYNC_DXGI;
  m7_fixed_submit(h,123,301,1104000,1105000,0);
  uint64_t refresh=m7_project_refresh(1105000,1100000,0,UINT32_MAX,1110000,120);
  assert(refresh==1108333 && !m7_project_refresh(1109000,1100000,0,UINT32_MAX,1110000,120));
  m7_fixed_match(h,123,301,refresh,1110000);
  s=m7_snapshot(&t,1110000,M7_PATH_OFF,116,120,1);
  assert(!s.handoff && !s.flip.samples && s.fixed.decoded.samples==1 && s.fixed.submitted.median_us==3333);
  assert(!s.fixed.error.samples);
  s.capture.displayed=1;
  s.capture.endpoint=M7_CAPTURE_MODELED_SUBMIT;
  assert(!m7_fixed_latency_ready(&s));
  s.capture.endpoint=M7_CAPTURE_BOUNDED_REFRESH;
  assert(m7_fixed_latency_ready(&s));
  s.capture.endpoint=M7_CAPTURE_MODELED_PRESENT;
  assert(m7_fixed_latency_ready(&s));
  s.capture.endpoint=M7_CAPTURE_DISPLAY;
  assert(!m7_fixed_latency_ready(&s)); // different presenter
}

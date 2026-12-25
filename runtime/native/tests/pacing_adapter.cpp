// Exercise the adapter used by the viewer, not just an upstream policy replay.
#include "../pacing_provider.h"
#include "../pacing_score.h"
#include "../provider_settings.h"
#include <dlfcn.h>
#include "../windows_present_mode.h"
#include <algorithm>
#include <cassert>
#include <cstdio>
#include <deque>
#include <utility>
#include <cstring>
struct GraphLabels {
  bool score=false, counts=false, history=false, raw=false, display=false, buffer=false;
  int stroke=0;
};
static void label(void *opaque,const char *text,int,int,uint32_t) {
  auto& labels=*static_cast<GraphLabels *>(opaque);
  labels.score |= strstr(text,"Smoothness: ") && strstr(text,"Goal: 99.50%");
  labels.counts |= strstr(text,"Failed ") && strstr(text,"eligible") && strstr(text,"unavoidable excluded");
  labels.history |= strstr(text,"History ") && strstr(text,"/120 s") && strstr(text,"Tolerance 0.50 ms");
  labels.raw |= strstr(text,"Raw misses ") && strstr(text,"Display matched ");
  assert(!strstr(text,"Client timing (CPU)"));
  labels.display |= strstr(text,"Present timing issues (30s):")!=nullptr;
  labels.buffer |= strstr(text,"Buffer budget")!=nullptr;
}
static void line(void *opaque,int,int,int,int,uint32_t,int stroke) {
  auto& labels=*static_cast<GraphLabels *>(opaque);
  labels.stroke = std::max(labels.stroke, stroke);
}
static void check_display_smoothness() {
  M7Vrr::ScoreWindow score;
  constexpr uint64_t window = 5000000;
  uint64_t now = 1;
  score.record(now,0,500,window);
  for (auto gap : {8000,8000,12000,8000})
    score.record(now += gap,gap,500,window);
  auto totals = score.snapshot(now,window);
  assert(totals.eligible == 4 && !totals.failed && !totals.worst_us);
  for (auto gap : {8500,7500,8501,7499,8000})
    score.record(now += gap,8000,500,window);
  score.breakSequence();
  score.record(now += 9000,8000,500,window);
  score.record(now += 8000,0,500,window);
  assert(!score.votesAt(now+window,window).eligible);
  totals = score.snapshot(now,window);
  assert(totals.eligible == 9 && totals.failed == 2 && totals.worst_us == 501);
  assert(totals.severity.duration_us == 76000 && totals.severity.loss_us == 2.);
  assert(m7_severity(40000,8000,500).loss_us == 40000.);
  assert(!m7_severity(40000,0,500).duration_us);
  assert(m7_severity_met({50.,10000},995000));
  M7PolicyStats plan{};
  plan.goal_ppm = 995000;
  m7_publish_score(&plan,&totals,{50.001,10000});
  assert(plan.quality_ppm == 994999);
  assert(!score.snapshot(now+window,window).severity.duration_us);
}
int main(int argc, char **argv) {
  check_display_smoothness();
  assert(argc == 2);
  void *module = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
  if (!module) { std::fprintf(stderr, "%s\n", dlerror()); return 1; }
  const auto query = reinterpret_cast<M7GetPacingV1>(dlsym(module, "m7_get_pacing_v1"));
  assert(query);
  const auto configure = reinterpret_cast<M7ConfigurePacingV1>(dlsym(module, "m7_configure_pacing_v1"));
  const M7SettingV1 wide[]={{"graph_line_width","4"},{}};
  const M7SettingV1 normal[]={{"graph_line_width","2"},{}};
  const M7SettingV1 badWidth[]={{"graph_line_width","40"},{}};
  assert(configure && configure(badWidth) != 0 && configure(wide) == 0);
  const M7PacingV1 *api = query();
  assert(m7_pacing_compatible(api));
  auto bad = *api; bad.version++; assert(!m7_pacing_compatible(&bad));
  assert(m7_pacing_has_capture_window(api));
  assert(api->size>=sizeof(M7PacingV1) && api->effective_plan);
  assert(m7_pacing_has_timed_ready(api));
  assert(m7_pacing_has_intended_interval(api));
  assert(m7_pacing_has_timed_slot(api));
  bad = *api; bad.size = offsetof(M7PacingV1,timed_slot);
  assert(m7_pacing_has_intended_interval(&bad) && !m7_pacing_has_timed_slot(&bad));
  bad = *api; bad.size = offsetof(M7PacingV1,intended_interval);
  assert(m7_pacing_has_timed_ready(&bad) && !m7_pacing_has_intended_interval(&bad));
  bad = *api; bad.size = offsetof(M7PacingV1,timed_ready);
  assert(m7_pacing_compatible(&bad) && !m7_pacing_has_timed_ready(&bad));
  bad = *api; bad.size = offsetof(M7PacingV1,effective_plan);
  assert(m7_pacing_compatible(&bad));
  M7PolicyStats legacy{}; legacy.applied_us = 123;
  m7_pacing_effective_plan(&bad,nullptr,&legacy);
  assert(legacy.applied_us==123);
  assert(m7_pacing_has_proposal(api));
  bad = *api; bad.size = offsetof(M7PacingV1,plan_with_proposal);
  assert(m7_pacing_compatible(&bad) && m7_pacing_has_capture_window(&bad) && !m7_pacing_has_proposal(&bad));
  bad = *api; bad.plan_with_proposal = nullptr;
  assert(m7_pacing_compatible(&bad) && !m7_pacing_has_proposal(&bad));
  bad = *api; bad.size = offsetof(M7PacingV1,capture_stats_with_window);
  assert(m7_pacing_compatible(&bad) && !m7_pacing_has_capture_window(&bad) && !m7_pacing_has_proposal(&bad));
  --bad.size; assert(!m7_pacing_compatible(&bad));
  bad = *api; bad.capture_stats_with_window = nullptr;
  assert(m7_pacing_compatible(&bad) && !m7_pacing_has_capture_window(&bad));
  bad = *api; bad.commit = nullptr; assert(!m7_pacing_compatible(&bad));
  assert(m7_present_mode(0, 0, 1, 116, 120, 1, 1, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(1, 0, 1, 116, 120, 1, 1, 1, 1) == M7_COMPOSITION_VRR);
  assert(m7_present_mode(1, 0, 1, 120, 120, 1, 1, 1, 1) == M7_DXGI_VRR_GUARDED);
  assert(m7_present_mode(1, 0, 0, 116, 120, 1, 1, 0, 1) == M7_DXGI_VRR_TEARING);
  assert(m7_present_mode(1, 0, 0, 120, 120, 1, 1, 1, 1) == M7_DXGI_VRR_TEARING);
  assert(m7_present_mode(1, 0, 0, 116, 120, 0, 1, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(1, 0, 1, 116, 120, 1, 0, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(0, 1, 1, 116, 120, 0, 1, 0, 1) == M7_COMPOSITION_FIXED);
  assert(m7_present_mode(0, 1, 1, 120, 120, 1, 1, 1, 1) == M7_COMPOSITION_FIXED);
  assert(m7_present_mode(0, 1, 1, 121, 120, 1, 1, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(0, 1, 0, 116, 120, 1, 1, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(0, 1, 1, 116, 120, 1, 0, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(0, 1, 1, 116, 120, 1, 1, 1, 0) == M7_DXGI_FIXED);
  assert(m7_present_mode(1, 1, 1, 116, 120, 0, 1, 0, 1) == M7_COMPOSITION_FIXED);
  assert(m7_present_mode(1, 1, 1, 120, 120, 1, 1, 0, 1) == M7_COMPOSITION_FIXED);
  assert(m7_present_mode(1, 1, 1, 116, 120, 0, 1, 0, 0) == M7_DXGI_FIXED);
  assert(m7_present_mode(1, 1, 1, 116, 120, 1, 0, 1, 1) == M7_DXGI_FIXED);
  assert(m7_present_mode(1, 1, 1, 116, 120, 1, 1, 1, 1) == M7_COMPOSITION_VRR);
  assert(!m7_mode_uses_vrr(M7_COMPOSITION_FIXED));
  assert(m7_mode_uses_vrr(M7_COMPOSITION_VRR));
  assert(m7_present_mode(1, 1, 1, 120, 120, 1, 1, 1, 1) == M7_DXGI_VRR_GUARDED);
  assert(m7_present_mode(1, 1, 0, 116, 120, 1, 1, 1, 1) == M7_DXGI_VRR_TEARING);
  assert(m7_present_mode(1, 1, 1, 116, 120, 1, 1, 1, 0) == M7_DXGI_VRR_GUARDED);
  assert(m7_ullm_rate_limit_hz(1, 1, 1, 144, 144, 1, 1, 1) == 144);
  assert(m7_ullm_rate_limit_hz(1, 1, 1, 144, 120, 1, 1, 1) == 120);
  assert(!m7_ullm_rate_limit_hz(1, 1, 1, 138, 144, 1, 1, 1));
  assert(!m7_ullm_rate_limit_hz(1, 1, 1, 144, 0, 1, 1, 1));
  assert(!m7_ullm_rate_limit_hz(1, 1, 1, 144, 144, 1, 0, 1));
  assert(!m7_ullm_rate_limit_hz(1, 1, 1, 144, 144, 1, 1, 0));
  assert(!m7_ullm_rate_limit_hz(1, 1, 1, 144, 144, 0, 1, 1));
  assert(!m7_ullm_rate_limit_hz(1, 1, 0, 144, 144, 1, 1, 1));
  assert(!m7_ullm_rate_limit_hz(1, 0, 1, 144, 144, 1, 1, 1));
  assert(!m7_ullm_rate_limit_hz(0, 1, 1, 144, 144, 1, 1, 1));
  int32_t settings[] = {1,1000,9950,120,500,1};
  Policy *p=api->open(60,120,1,1,1,0,settings); assert(p);
  uint64_t maxBudget=0,maxEvaluated=0,maxIntervals=0,now=0;
  for (unsigned pass=0;pass<2;pass++) {
    api->reset(p);
    for(unsigned i=0;i<2400;i++) {
      uint64_t slot=2000000ULL+uint64_t(i)*1000000/60;
      uint64_t arrive=slot+(i%7==0 ? 5500 : 0);
      M7FrameMeta m={{i,0xffff0000U+1500*i,1,0},0,0,0,0,0};
      if(pass) {m.receive_us=arrive-300; m.reassembled_us=arrive; m.decode_submit_us=arrive+100;}
      now=arrive+1200;
      int latch; uint64_t target=api->plan(p,&m,now,now+10,&latch);
      api->prepared(p,now+10,now+100);
      api->commit(p,i+1,now+200,1,0,target);
      { // Feed matched timestamps, including the first two frames.
        auto display=std::max(now+220,target);
        api->displayed(p,i+1,display,display+50);
      }
      M7PolicyStats s{}; api->snapshot(p,std::max(now+300,target+50),&s,nullptr,0);
      assert(s.applied_us<=s.cap_us && s.goal_ppm==995000);
      assert(!s.samples); // production VRR18 learns from intervals, not producer percentiles
      if (pass) {maxBudget=std::max(maxBudget,s.applied_us); maxEvaluated=std::max(maxEvaluated,s.evaluated_us); maxIntervals=std::max(maxIntervals,s.present_intervals); }
    }
  }
  M7GraphFrame pts[64]{}; assert(api->points(p,now,pts,64)==64);
  assert(pts[63].frame==2400 && pts[63].display_interval_us && (pts[63].valid&2));
  std::printf("Jitter replay: %llu us evaluated, %llu present intervals, peak applied buffer %llu us\n",(unsigned long long)maxEvaluated,(unsigned long long)maxIntervals,(unsigned long long)maxBudget);
  assert(maxEvaluated>30000000 && maxIntervals>0 && maxBudget>0);
  GraphLabels labels; M7GraphCanvas canvas{&labels,label,line};
  // Configuring the next open cannot alter an existing policy's picture.
  assert(configure(normal) == 0);
  assert(api->draw_graph(api->capture_graph(p,now),&canvas)==582);
  assert(labels.stroke == 4);
  assert(labels.score && labels.counts && labels.history && labels.raw && labels.display && labels.buffer);
  api->reset(p); M7PolicyStats empty{}; api->snapshot(p,now,&empty,nullptr,0);
  assert(!empty.active && !api->points(p,now,pts,64)); api->close(p);
  // Run through the viewer ABI: scheduled fixed refresh must assign distinct
  // windows on the actual display grid even with patterned decoder jitter.
  const int legacyLow[6]={0,500,9900,60,250,0}, legacyHigh[6]={0,4000,9995,300,2000,1};
  const int fallback[6]={1,4000,9995,300,2000,1}; // VRR requested but display not capable
  const int *profiles[]={nullptr,legacyLow,legacyHigh,fallback};
  uint64_t reference[300]{}; M7PolicyStats snapshots[300]{};
  for(unsigned profile=0;profile<4;++profile) {
    p=api->open(120,120,0,1,1,1,profiles[profile]); assert(p);
    constexpr uint64_t period=8333, origin=2000000;
    uint64_t previous=0;
    for (unsigned i=0;i<300;++i) {
      auto frame=origin+i*period;
      now=frame+(i%7==0 ? 3100 : 150);
      M7FrameMeta m={{i,750*i,1,0},now-150,now-125,now-100,0,0};
      int latch; auto target=api->plan(p,&m,now,now+10,&latch);
      if(i>25) {
        assert((target-origin+period/3)%period==0);
        assert(target==previous+period);
      }
      api->prepared(p,now+10,now+100); api->commit(p,i+1,now+200,1,0,target);
      api->displayed(p,i+1,frame+period,frame+period+50);
      M7PolicyStats s{}; api->snapshot(p,std::max(now+300,target+50),&s,nullptr,0);
      assert(s.active && !s.goal_ppm && !s.tolerance_us && s.applied_us<=s.cap_us);
      if(!profile) {reference[i]=target;snapshots[i]=s;}
      else {assert(reference[i]==target);assert(!std::memcmp(&snapshots[i],&s,sizeof(s)));}
      previous=target;
    }
    api->close(p);
  }
  // A requested VRR profile must not disable the handoff when the renderer
  // actually qualified fixed-refresh ULLM instead.
  for (const int *profile : {static_cast<const int *>(nullptr), fallback + 0}) {
    p=api->open(120,120,0,1,1,M7_FIXED_ONE_PENDING,profile); assert(p);
    M7FrameMeta meta={{1,750,1,0},0,0,0,0,0};
    int latch;
    assert(api->plan(p,&meta,2000000,2000010,&latch)==0);
    api->close(p);
  }
  // The display reference follows host gaps plus intentional retiming.
  // A later enqueue must never become the next frame's reference.
  for (int smooth : {0,1}) {
    int options[] = {1,4000,9950,120,500,smooth};
    p = api->open(116,120,1,1,1,0,options);
    assert(p && !api->intended_interval(p) && !api->timed_slot(p));
    uint64_t previousSlot = 0;
    uint32_t ticks = 0;
    for (unsigned i=1; i<=105; ++i) {
      const unsigned step = i==101 ? 945 : i==103 ? 1550 : 776;
      ticks += step;
      const uint64_t at = 2000000ULL + ticks*100/9;
      M7FrameMeta m = {{i,ticks,1,0},at,at+3000,at+3010,0,0};
      int latch;
      auto slot = api->plan(p,&m,at+4000,at+4001,&latch);
      auto reference = api->timed_slot(p);
      api->prepared(p,at+4001,at+4200);
      api->commit(p,i,at+4300,1,latch,slot + (i==101 ? 2000 : 0));
      const auto intended = api->intended_interval(p);
      if (i>10) assert(reference && previousSlot && reference-previousSlot==intended);
      previousSlot = reference;
      if (i==101) assert(smooth ? intended>=10000 && intended<10500 : intended==10500);
      if (i==103) assert(intended>=17221 && intended<=17223);
    }
    api->reset(p);
    assert(!api->intended_interval(p) && !api->timed_slot(p));
    api->close(p);
  }
  dlclose(module);
}

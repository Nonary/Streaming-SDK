#undef NDEBUG
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <SDL3/SDL.h>
#include <GL/gl.h>
#include "../repair_provider.h"

enum { W=256, H=128 };
static uint32_t pixels[W*H], output[W*H];
static uint8_t pattern(int x, int y) {
  unsigned n = (unsigned)(x + y*1021) * 2654435761u;
  return 75 + ((n >> 24) ^ (n >> 16)) % 87;
}

// 116 FPS on a 120 Hz Wayland VRR output. Alternate +/- 1/3 ms of
// original phase, inject larger late pictures, then return to clean input.
// A phase error every eighth picture still needs the shader near refresh.
static void check_adaptive(const M7MediaV1 *api, void *vk, uint32_t lead) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  unsigned passes = 0;
  for (unsigned i=1; i<=360; ++i) {
    int burst = i>=121 && i<=240;
    int outlier = burst && i%8==4;
    int skew = burst ? (outlier ? 90 : 0) : (i%2 ? 30 : -30);
    uint32_t stamp = UINT32_MAX-100000 + i*90000/116 + skew;
    uint64_t arrival = 1000000 + i*1000000/116 + i*131%400;
    M7FrameMeta meta = {.tags={i,stamp,1,1},.receive_us=arrival-2000,
        .reassembled_us=arrival,.decode_submit_us=arrival+100};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+250,.refresh_us=8333}};
    M7WaylandRepairFrameV1 f = {.base={.size=sizeof(f),.epoch=1,.id=i,.frame=&meta,
        .schedule=&plan.base,.previous_target_us=previous,.now_us=arrival+260},.adaptive=1};
    uint32_t phase = 0;
    int run = repair(vk,&f.base,&phase);
    assert(run == outlier);
    if (run) {
      ++passes;
      assert(plan.fraction>0 && plan.fraction<1 && plan.base.target_us);
    }
    // The last outlier was 236. Don't start a second window of holds
    // when repair gives the quiet source back to regular VRR.
    if (i<=120 || i>=268) assert(!plan.base.target_us && !plan.base.source_period_us);
    if (plan.base.target_us) {
      assert(plan.base.target_us >= previous+8333 && plan.base.source_period_us>8333);
      assert(plan.base.target_us <= meta.receive_us+25000);
    }
    previous = plan.base.target_us ? plan.base.target_us : 1000000+i*1000000/116+lead;
  }
  assert(passes==15);
}

// A slower game still gets paced originals. Small phase noise should not
// reappear in the deadlines when consecutive pictures are within tolerance.
static void check_quiet_originals(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  for (unsigned i=1; i<=180; ++i) {
    uint32_t stamp = i*1500 + (i%2 ? 15 : -15);
    uint64_t arrival = 1000000 + i*1000000/60;
    M7FrameMeta meta = {.tags={i,stamp,1,1},.reassembled_us=arrival,.decode_submit_us=arrival};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+250,.refresh_us=8333}};
    M7WaylandRepairFrameV1 f = {.base={.size=sizeof(f),.epoch=1,.id=i,.frame=&meta,
        .schedule=&plan.base,.previous_target_us=previous,.now_us=arrival+260},.adaptive=1};
    uint32_t phase = 0;
    assert(!repair(vk,&f.base,&phase));
    if (i>100) {
      assert(plan.base.target_us>=previous+16640 && plan.base.target_us<=previous+16690);
    }
    previous = plan.base.target_us ? plan.base.target_us : arrival+6500;
  }
}

// A 72 FPS source with a recurring late frame and a small early original.
// Check motion against an independent 90 kHz clock across the transition.
static void check_variable(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  uint32_t prior_phase = 0;
  unsigned worst = 0, change = 0, passes = 0;
  for (unsigned i=1; i<=360; ++i) {
    static const int skew[] = {0, 180, 0, -18, 0, -100, 0, -42};
    uint32_t stamp = i*1250 + skew[i%8];
    uint64_t arrival = 1000000 + stamp*100/9;
    M7FrameMeta meta = {.tags={i,stamp,1,1},.receive_us=arrival-2400,
        .reassembled_us=arrival,.decode_submit_us=arrival+100};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+4500,.refresh_us=8333}};
    M7WaylandRepairFrameV1 f = {.base={.size=sizeof(f),.epoch=1,.id=i,.frame=&meta,
        .schedule=&plan.base,.previous_target_us=previous,.now_us=arrival+4600},.adaptive=1};
    uint32_t phase = 0;
    int run = repair(vk,&f.base,&phase);
    assert(run==0 || run==1);
    if (!run) phase = stamp;
    if (i>120) {
      assert(plan.base.target_us>=previous+8333 && plan.base.target_us<=meta.receive_us+25000);
      int step = (int)(plan.base.target_us-previous);
      int motion = (int)((phase-prior_phase)*100/9);
      unsigned err = (unsigned)abs(step-motion);
      if (err>worst) worst=err;
      unsigned delta = (unsigned)abs(step-13889);
      if (delta>change) change=delta;
      passes+=run;
    }
    previous = plan.base.target_us ? plan.base.target_us : arrival+11000;
    prior_phase = phase;
  }
  fprintf(stderr, "72 FPS worst motion error %u us, worst interval error %u us, %u passes\n", worst, change, passes);
  assert(worst <= 250 && change <= 250);
  assert(passes >= 60 && passes <= 120);
}

// Vulkan reports the decode submission before GPU work is finished.
// Inject one long frame after a locked 72 FPS run, including RTP wrap.
// No extra pictures may be queued to cover the missing motion.
static void check_spike(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  enum { SHORT, LONG, LOSS, BREAK, STALE, IDLE, BURST };
  for (int test=SHORT; test<=BURST; ++test) {
    api->reset(vk);
    uint64_t previous = 0, submitted = 0;
    uint32_t elapsed = 0;
    unsigned corrected = 0;
    for (unsigned i=1; i<=220; ++i) {
      int hit = i==160;
      uint32_t gap = hit ? (test==IDLE ? 5400 : test==SHORT ? 2250 : 3000) : 1250;
      if (test==BURST && i>160 && i<=163) gap=750;
      elapsed += gap;
      uint32_t stamp = UINT32_MAX-200000 + elapsed;
      uint64_t arrival = 1000000 + (uint64_t)elapsed*100/9;
      uint64_t start = arrival+100;
      if (submitted+180 > start) start = submitted+180;
      if (hit && test==STALE) start += 26000;
      unsigned seq = i + (test==BREAK && i>=160);
      M7FrameMeta meta = {.tags={seq,stamp,1,1},.receive_us=arrival-3000,
          .reassembled_us=arrival,.decode_submit_us=start,.lost_packets=hit && test==LOSS};
      M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=start+310,.refresh_us=8333}};
      M7WaylandRepairFrameV1 f = {.base={.size=sizeof(f),.epoch=1,.id=i,.frame=&meta,
          .schedule=&plan.base,.previous_target_us=previous,.now_us=start+320},.adaptive=1};
      uint32_t phase = 0;
      int run = repair(vk,&f.base,&phase);
      uint64_t target = plan.base.target_us;
      if (target) {
        assert(target >= previous+8333 && target <= meta.receive_us+25000);
        assert(plan.base.source_period_us>8333 && plan.base.source_period_us<=25000);
      }
      if (run) {
        assert(target && plan.fraction>=.5f && plan.fraction<=1.25f);
        ++corrected;
      }
      if (hit && (test==SHORT || test==LONG || test==BURST)) {
        assert(run==1 && plan.fraction<1 && stamp-phase<gap);
        assert(target>=start+8300 && target-previous <= (test==SHORT ? 18000 : 25000));
      } else if (hit || (i==161 && test==LOSS)) {
        assert(!run);
      }
      if (i>160 && i<166 && (test==SHORT || test==LONG))
        assert(target && target-previous<19000);
      if (i>210 && test!=STALE)
        assert(!run && target>=previous+13380 && target<=previous+14400);
      previous = target ? target : start+8200;
      submitted = previous-1600;
    }
    if (test==SHORT || test==LONG) assert(corrected>=2 && corrected<=20);
  }
}

// The extended request is optional. Verify low steady-state latency,
// eligibility across wrap, and suppression after loss or a broken pair.
static void check_stall_plan(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  for (unsigned i=1; i<=220; ++i) {
    uint32_t stamp = UINT32_MAX-100000 + i*1500;
    uint64_t arrival = 1000000 + (uint64_t)i*1000000/60;
    M7FrameMeta meta = {.tags={i+(i>=160),stamp,1,i<180},
        .receive_us=arrival-3000,.reassembled_us=arrival,.decode_submit_us=arrival+100,
        .lost_packets=i==130};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+410,.refresh_us=8333}};
    M7StallPlanV1 stall = {0};
    M7StallRepairFrameV1 request = {.wayland={
        .base={.size=sizeof(request),.epoch=1,.id=i,.frame=&meta,.schedule=&plan.base,
          .previous_target_us=previous,.now_us=arrival+420},.adaptive=i!=200},.stall=&stall};
    uint32_t phase = 0;
    assert(!repair(vk,&request.wayland.base,&phase));
    if (i<6 || i==130 || i==131 || (i>=160 && i<=164) ||
        (i>=180 && i<=184) || i==200) {
      assert(!stall.wait_us && !stall.fraction);
    } else {
      assert(stall.wait_us==10000 && stall.fraction>1.f && stall.fraction<=1.75f);
      assert((stall.fraction-1.f)*1500<750.f);
    }
    if (i>=100 && i<130) {
      assert(plan.base.target_us >= previous+16640 && plan.base.target_us <= previous+16690);
      assert(plan.base.target_us <= meta.receive_us+15000);
    }
    previous = plan.base.target_us ? plan.base.target_us : arrival+8200;
  }
}

// GPU time is reported only for completed commands. An absent timestamp
// must not cause a zero-cost decode or keep a stale estimate forever.
static void check_gpu_budget(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  for (unsigned i=1; i<=70; ++i) {
    uint64_t arrival = 1000000 + (uint64_t)i*1000000/60;
    M7FrameMeta meta = {.tags={i,i*1500,1,1},.receive_us=arrival-2000,
        .reassembled_us=arrival,.decode_submit_us=arrival+100};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+410,.refresh_us=8333}};
    uint64_t earliest = UINT64_MAX;
    M7GpuRepairFrameV1 request = {.base.wayland={
        .base={.size=sizeof(request),.epoch=1,.id=i,.frame=&meta,.schedule=&plan.base,
          .previous_target_us=previous,.now_us=arrival+420},.adaptive=1},
        .gpu_decode_us=i==23 ? 50000 : i>=20 && i<40 ? 6000 : 0,
        .earliest_us=&earliest};
    uint32_t phase = 0;
    assert(!repair(vk,&request.base.wayland.base,&phase));
    if (i<=12) assert(!earliest && !plan.base.target_us);
    else {
      // One outlier in four observations does not move the upper quartile.
      uint64_t decode = i>=23 && i<=43 ? 6000 : 4300;
      assert(earliest == meta.decode_submit_us+decode+1850);
      assert(plan.base.target_us >= earliest && plan.base.target_us <= meta.receive_us+25000);
    }
    previous = plan.base.target_us ? plan.base.target_us : arrival+10000;
  }
}

static void check_observe_only(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  unsigned passes = 0;
  for (unsigned i=1; i<=240; ++i) {
    uint32_t stamp = i*1500+(i%2 ? 180 : 0);
    uint64_t arrival = 1000000+(uint64_t)stamp*100/9;
    M7FrameMeta meta = {.tags={i,stamp,1,1},.receive_us=arrival-2000,
        .reassembled_us=arrival,.decode_submit_us=arrival+100};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+410,.refresh_us=8333}};
    M7StallPlanV1 stall = {0};
    M7AdaptiveRepairFrameV1 request = {.observe_only=i<=80 || i>160};
    request.base.base.stall = &stall;
    request.base.base.wayland.adaptive = 1;
    M7RepairFrameV1 *f = &request.base.base.wayland.base;
    *f = (M7RepairFrameV1){.size=sizeof(request),.epoch=1,.id=i,.frame=&meta,
        .schedule=&plan.base,.previous_target_us=previous,.now_us=arrival+420};
    uint32_t phase = 0;
    int run = repair(vk,f,&phase);
    if (request.observe_only) {
      assert(!run && !plan.base.target_us && !plan.base.source_period_us && !plan.fraction);
      if (i>=12) assert(stall.wait_us);
    } else passes += run;
    previous = plan.base.target_us ? plan.base.target_us : arrival+14000;
  }
  assert(passes>60);
}

// At 90 FPS, 5.6 ms of decode plus a 5.1 ms repair and submission
// headroom no longer fits. A single fast original must not rearm repair.
static void check_gpu_overload(const M7MediaV1 *api, void *vk) {
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  api->reset(vk);
  uint64_t previous = 0;
  for (unsigned i=1; i<=100; ++i) {
    int late = i>=36 && i%8==4;
    uint64_t arrival = 1000000 + (uint64_t)i*1000000/90;
    M7FrameMeta meta = {.tags={i,i*1000+(late ? 90 : 0),1,1},.receive_us=arrival-2000,
        .reassembled_us=arrival,.decode_submit_us=arrival+100};
    M7VulkanRepairScheduleV1 plan = {.base={.decoded_us=arrival+410,.refresh_us=8333}};
    M7GpuRepairFrameV1 request = {.base.wayland={
        .base={.size=sizeof(request),.epoch=1,.id=i,.frame=&meta,.schedule=&plan.base,
          .previous_target_us=previous,.now_us=arrival+420},.adaptive=1},
        .gpu_decode_us=5600,.gpu_draw_us=i==38 ? 5100 : 1200};
    uint32_t phase = 0;
    int run = repair(vk,&request.base.wayland.base,&phase);
    // The result from frame 36 arrives two slots later. Pace the late
    // originals. A short follow-up can fall back to ordinary VRR.
    if (i==36 || i==76) assert(run && plan.fraction<1);
    if (i>=38 && i<70) {
      assert(!run && !plan.fraction);
      if (late) assert(plan.base.target_us && plan.base.source_period_us>11600);
      assert(plan.base.target_us <= meta.receive_us+25000);
    }
    previous = plan.base.target_us ? plan.base.target_us : arrival+12000;
  }
}

int main(void) {
  assert(SDL_Init(SDL_INIT_VIDEO));
  SDL_Window *window = SDL_CreateWindow("FSR", W, H, SDL_WINDOW_HIDDEN|SDL_WINDOW_OPENGL);
  assert(window);
  SDL_SetHint(SDL_HINT_RENDER_DRIVER, "opengl");
  SDL_Renderer *renderer = SDL_CreateRenderer(window,NULL);
  assert(renderer);
  SDL_Texture *texture = SDL_CreateTexture(renderer,SDL_PIXELFORMAT_RGBA32,SDL_TEXTUREACCESS_STREAMING,W,H);
  assert(texture);
  SDL_RenderClear(renderer);
  SDL_RenderPresent(renderer);
  const M7MediaV1 *api = m7_get_media_v1();
  M7RepairFn repair = ((const M7RepairMediaV1 *)api)->repair;
  M7SettingV1 settings[] = {{"enabled","false"}, {NULL,NULL}};
  M7RepairOpenV1 info = {.base={.size=sizeof(info),.width=W,.height=H,.settings=settings,.format=1},
                        .device=renderer,.interval_tolerance_us=500};
  assert(!api->open(&info.base));
  settings[0].value = "true";
  void *p = api->open(&info.base);
  assert(p);
  assert(api->capabilities & M7_REPAIR_VULKAN_FSR);
  info.base.flags = M7_VIDEO_HDR | M7_REPAIR_VULKAN_FSR;
  info.base.format = 0x80000;
  assert(!api->open(&info.base));
  info.device = NULL;
  void *vk = api->open(&info.base);
  assert(vk);
  enum { CLEAN, LATE, EARLY, CUT, STILL, LOSS, GAP, MISSED, SMALL };
  for (int test=CLEAN; test<=SMALL; ++test) {
    api->reset(p);
    api->reset(vk);
    for (int i=1; i<=17; ++i) {
      int last = i==17;
      int skew = !last || test==CLEAN ? 0 : test==EARLY ? -180 : test==SMALL ? 30 : 300;
      M7FrameMeta meta = {.tags={i+(last && test==GAP),i*900+skew,1,0},
          .reassembled_us=i*10000,.decode_submit_us=i*10000,.lost_packets=last && test==LOSS};
      M7RepairScheduleV1 plan = {.decoded_us=i*10000+3000,.refresh_us=test==EARLY ? 10000 : 6000};
      M7RepairFrameV1 f = {.size=sizeof(f),.epoch=1,.id=i,.frame=&meta,.schedule=&plan,
          .previous_target_us=i*10000,.now_us=i*10000+(last && test==MISSED ? 9900 : 4000)};
      int offset = last && test!=STILL ? 8 : 0;
      for (int j=0; j<W*H; ++j)
        pixels[j] = last && test==CUT ? 0xffffffffu :
            0xff000000u | (pattern(j%W-offset,j/W)*0x10101u);
      assert(SDL_UpdateTexture(texture,NULL,pixels,W*4));
      assert(SDL_RenderClear(renderer));
      assert(SDL_RenderTexture(renderer,texture,NULL,NULL));
      uint32_t phase = 0;
      int result = repair(p,&f,&phase);
      M7VulkanRepairScheduleV1 motion = {.base={
          .decoded_us=plan.decoded_us, .refresh_us=plan.refresh_us}};
      f.schedule = &motion.base;
      uint32_t vk_phase = 0;
      assert(repair(vk,&f,&vk_phase)==result);
      assert(vk_phase==phase && plan.target_us==motion.base.target_us &&
             plan.source_period_us==motion.base.source_period_us);
      assert(motion.fraction==(result ? (test==EARLY ? 1.25f : .75f) : 0.f));
      assert(result == (last && test>=LATE && test<=STILL));
      if (result) assert(phase==i*900 && plan.target_us && plan.source_period_us==10000);
      if (last) {
        SDL_Surface *shot = SDL_RenderReadPixels(renderer,NULL);
        assert(shot && shot->w==W && shot->h==H);
        assert(SDL_ConvertPixels(W,H,shot->format,shot->pixels,shot->pitch,SDL_PIXELFORMAT_RGBA32,output,W*4));
        SDL_DestroySurface(shot);
        int exact=0, count=0;
        for (int y=16; y<H-16; ++y) for (int x=16; x<W-16; ++x) {
          int expected = test==LATE || test==EARLY ? pattern(x-(test==LATE ? 6 : 10),y) : pixels[y*W+x]&255;
          exact += (output[y*W+x]&255)==(unsigned)expected;
          ++count;
        }
        fprintf(stderr, "case %d: %d/%d exact\n",test,exact,count);
        assert(test==LATE || test==EARLY ? exact>count*95/100 : exact==count);
      }
      SDL_RenderPresent(renderer);
    }
  }
  check_adaptive(api,vk,6500);
  info.base.width=3840;
  info.base.height=2160;
  void *uhd = api->open(&info.base);
  assert(uhd);
  check_adaptive(api,uhd,9300);
  check_variable(api,uhd);
  check_spike(api,uhd);
  check_stall_plan(api,uhd);
  check_gpu_budget(api,uhd);
  check_gpu_overload(api,uhd);
  check_observe_only(api,uhd);
  api->close(uhd);
  check_quiet_originals(api,vk);
  api->close(p);
  api->close(vk);
  SDL_DestroyTexture(texture);
  SDL_DestroyRenderer(renderer);
  SDL_DestroyWindow(window);
  SDL_Quit();
}

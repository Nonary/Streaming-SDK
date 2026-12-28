#include "../sdl_hud.c"
#include "../../../modules/hud/compact.c"
#include <assert.h>
#include "../capture_clock.h"

static int32_t reject_rows(const void *sample, void *content) {
    (void)sample;
    M7HudContentV1 *edit = content;
    edit->count = 17;
    edit->latency[0] = 0;
    return 1;
}

static uint64_t generation = 1;
static M7DisplayHud displayHud = {.recent=300,.severity={0.,3000000},.missed=0,.timed=1,.smooth=1,.packet_median_us=6600,.submit_median_us=4000};
M7DisplayHud ml_feedback_display_hud(void *tracker, uint64_t now) {
    (void)tracker; (void)now;
    return displayHud;
}
int ml_capture_clock(uint64_t host, M7CaptureClock *out) {
    (void)host;
    *out = (M7CaptureClock){-500000, 210, generation};
    return 1;
}

int ml_feedback_snapshot(void *tracker, uint64_t now, M7PolicyStats *stats, int32_t *flip, M7RepaintStats *repaint, M7PacingScore *score) {
    (void)tracker;
    if (now >= 2000000) {
        *stats = (M7PolicyStats){.active=1,.applied_us=0,.extra_us=1500,.evaluated_us=1000000,
            .quality_ppm=995800,.goal_ppm=995000,.tolerance_us=500};
        *score = (M7PacingScore){.eligible=750,.failed=1,.unavoidable=3,.worst_us=6123,
            .history_us=6250000,.window_us=120000000,.accepted=760,.matched=757,.display=1};
        *flip = 4000;
        if (displayHud.limit_us) score->unavoidable=0;
        assert(repaint->submitted==116 && repaint->reconstructed==29);
        *repaint = (M7RepaintStats){1000,125,12300,2};
    }
    return 0;
}

M7DisplayPacing ml_feedback_display_pacing(void *tracker) {
    return tracker ? (M7DisplayPacing){3,116,112,960000,17,2,8,3,1} : (M7DisplayPacing){0};
}

static void check_snapshot(SdlTiming *timing) {
    for (uint64_t id=1; id<=5; ++id) {
        uint64_t submit = 1000000 + 10000*id;
        ml_timing_frame(timing,id,submit,submit+800,submit-500,submit-200);
        // The third callback is software-estimated, so it must not bridge
        // display intervals. Duplicate hardware feedback must be ignored.
        ml_timing_display(timing,id,submit+1000,2,id!=3);
        ml_timing_display(timing,id,submit+1100,2,id!=3);
    }
    ml_timing_display(timing,200,1058000,2,1);
    M7TimingSnapshot s;
    assert(!ml_sdl_snapshot(timing,1060000,NULL,100,144,&s,sizeof s-1));
    assert(ml_sdl_snapshot(timing,1060000,NULL,100,144,&s,sizeof s));
    assert(s.fps==100 && s.hz==144 && s.last_flip_us==1051000 && s.epoch==1);
    assert(s.submit.samples==4 && s.submit.median_us==10000);
    assert(s.prep.samples==5 && s.prep.p95_us==300);
    assert(s.flip.samples==2 && s.flip.median_us==10000);
    assert(s.error.samples==4 && s.error.median_us==200);
    M7GraphFrame points[4];
    assert(ml_sdl_points(timing,points,4)==4 && points[0].frame==2);
    assert(points[0].display_interval_us==10000 && points[0].display_kind==1);
    assert(!points[1].display_interval_us && !points[2].display_interval_us);
    assert(points[3].submit_interval_us==10000 && points[3].target_interval_us==10000);
    assert(ml_sdl_snapshot(timing,1400000,NULL,100,144,&s,sizeof s));
    assert(!s.flip.samples && !s.error.samples && s.submit.samples);
    ml_timing_reset(timing);
    assert(ml_sdl_snapshot(timing,1410000,NULL,100,144,&s,sizeof s));
    assert(!s.submit.samples && !s.prep.samples && !s.last_flip_us && s.epoch==2);
    assert(!ml_sdl_points(timing,points,4));
}

int main(int argc, char **argv) {
    char motion[96];
    M7DisplayPacing example = ml_feedback_display_pacing(motion);
    append_motion(motion,sizeof motion,example);
    assert(!strcmp(motion," | Motion misses 2 | Pairs 112/115"));
    append_motion(motion,sizeof motion,(M7DisplayPacing){0});
    assert(!strcmp(motion," | Motion misses 0 | Pairs 0/0"));
    size_t size;
    void *font = SDL_LoadFile("assets/ModeSeven.ttf", &size);
    assert(font);
    SDL_Surface *screen = SDL_CreateSurface(1280,800,SDL_PIXELFORMAT_ARGB8888);
    assert(screen);
    SDL_Renderer *renderer = SDL_CreateSoftwareRenderer(screen);
    assert(renderer);
    SdlTiming *timing = ml_timing_open();
    ml_stats_start(1000000,NULL);
    check_snapshot(timing);
    SdlHud *hud = ml_sdl_hud_create(renderer,font,(int)size,timing,classic);
    assert(hud);
    ml_stats_start(1000000,NULL);
    assert(ml_sdl_hud_draw(hud,renderer,1000000,2560,1440,116,"PyroWave",NULL) < 80);
    for (unsigned i=0;i<116;i++) {
        uint64_t t=1000000+i*8620;
        ml_stats_input(t,i,i*776,1,43,2,1,500000,t-600,t);
        // Two warm-up slots have no timestamps. The others alternate between
        // 1 and 2 ms draws, independent of CPU render and decode time.
        ml_stats_gpu_frame(t+1300,t,t+100,i<2 ? 0 : 1200,i<2 ? 0 : 1000+(i%2)*1000);
        M7FrameMeta meta = {.capture_host_us=t+500000-5900};
        ml_timing_frame(timing,i+1,t+2600,t+6500,t+1200,t+2300);
        ml_timing_submit(hud->timing,i+1,t+2600,&meta);
        if (i != 3) ml_timing_display(hud->timing,i+1,t+6600,2,1);
        ml_stats_render(t+2800,t+1300,t+2100,t+2600,1,i%4==0);
    }
    SDL_SetRenderDrawColor(renderer,52,70,88,255);
    SDL_RenderClear(renderer);
    for (unsigned i=0;i<100;i++) ml_stats_changed_pixels(1900000+i,i<5 ? 20 : 0,100);
    int bottom=ml_sdl_hud_draw(hud,renderer,2000000,2560,1440,116,"PyroWave",NULL);
    SDL_RenderPresent(renderer);
    assert(bottom == 8+16*STEP+4);
    assert(strstr(hud->compact.latency,"Capture-to-Render: median 12.5 / p95 12.5 / ±0.3 ms"));
    assert(strstr(hud->compact.policy,"VRR buffer: 0.00 ms | Smooth VRR: on"));
    assert(strstr(hud->compact.policy,"Pixels changed 1.00%\n"));
    assert(strstr(hud->compact.policy,"Smooth VRR: on | Smoothness 5s: 100.00%"));
    assert(strstr(hud->compact.policy,"Packet-flip p50: 6.60 ms"));
    assert(!strstr(hud->compact.policy,"extra") && !strstr(hud->compact.policy,"Plan:"));
    assert(strstr(hud->compact.policy,"Smoothness 6/120s: 99.58% | Goal: 99.50% | Display misses 1/750 | Excl. 3\n"));
    assert(strstr(hud->compact.policy,"FSR est. +1.23 pp | Passes 12.5% | Edited 5.0%"));
    assert(hud->area.w < WIDTH);
    assert(hud->previous.rendered==116 && hud->previous.received_mbps==464);
    assert(hud->previous.gpu_draw_us==1500 && hud->previous.decode_samples==114);
    M7StreamLines lines;
    m7_stream_layout(&lines,&hud->previous,&hud->remote,2560,1440,116,"PyroWave",0);
    assert(lines.count==12);
    M7StreamLines combined;
    m7_stream_layout(&combined,&hud->previous,&hud->remote,2560,1440,116,"PyroWave",1);
    assert(combined.count==11);
    assert(!strcmp(combined.text[3],"Rendering frame rate: 116.00 FPS"));
    M7PacingScore score = {.eligible=750,.failed=1,.unavoidable=3,.worst_us=6123,.accepted=760,.matched=757};
    assert(!strcmp(combined.text[0],"Video stream: 2560x1440 116.00 FPS (Codec: PyroWave)"));
    combined.count=3;
    append_replay_score(&combined,&score);
    assert(combined.count==4 && !strcmp(combined.text[3],"Raw misses 4/753 | Worst error 6.123 ms | Display matched 757/760 accepted"));
    combined.count=3;
    append_replay_score(&combined,&(M7PacingScore){0});
    assert(strstr(combined.text[3],"Raw misses 0/0 | Worst error N/A"));
    assert(!strcmp(lines.text[10],"Frame queue / render: 0.80 / 0.70 ms | GPU draw: 1.50 ms"));
    for (int row=0;row<16;row++) {
        int ink=0;
        for (int y=8+row*STEP;y<8+(row+1)*STEP;y++) {
            uint32_t *pixels=(uint32_t *)((char *)screen->pixels+y*screen->pitch);
            for (int x=8;x<screen->w;x++) ink+=(pixels[x]&0xffffff)==0xd4ff00;
        }
        assert(ink>50);
    }
    if (argc>1) assert(SDL_SaveBMP(screen,argv[1]));
    // Same history, custom layout and scale, both renderer outputs.
    const uint8_t layout[6] = {125, 4, 1, 3, 2, 8};
    SdlHud *custom = ml_sdl_hud_create(renderer,font,(int)size,timing,layout);
    assert(custom && custom->custom);
    int diagnostic = ml_sdl_hud_draw(custom,renderer,2000000,2560,1440,116,"PyroWave",NULL);
    assert(custom->area.h == GRAPH_H+5*STEP+4);
    assert(diagnostic == 8 + (int)(1.25f*custom->area.h));
    M7TimingSnapshot snapshot = {0};
    assert(ml_sdl_snapshot(timing,2000000,NULL,116,120,&snapshot,sizeof snapshot));
    assert(snapshot.capture.endpoint==M7_CAPTURE_DISPLAY && snapshot.capture.displayed);
    HudRows rows = arrange(custom,&lines,&hud->compact,&snapshot);
    assert(rows.count==5 && rows.graph && strstr(rows.text[1],"CPU render prep"));
    assert(strstr(rows.text[2],"Display interval") && strstr(rows.text[3],"CPU submit interval"));
    assert(strstr(rows.text[4],"Display minus target"));
    SdlHud *vulkan = ml_sdl_hud_create(NULL,font,(int)size,timing,layout);
    assert(vulkan && !ml_sdl_hud_draw(vulkan,NULL,2000000,2560,1440,116,"PyroWave",NULL));
    int w,h,stride;
    uint64_t revision;
    const uint32_t *pixels=ml_sdl_hud_pixels(vulkan,&w,&h,&stride,&revision);
    assert(w==custom->area.w && h==custom->area.h && stride==WIDTH && revision==1);
    assert(!memcmp(pixels,custom->pixels,sizeof custom->pixels));
    ml_sdl_hud_close(vulkan);
    ml_sdl_hud_close(custom);
    // Both paths see the signed module ABI, including completed video samples.
    // Exercise the reference formatter on actual metrics and check that a
    // malformed update cannot partially replace compact rows.
    const uint8_t stream_only[6] = {100,6,0,0,0,0};
    SdlHud *edited = ml_sdl_hud_create(renderer,font,(int)size,timing,stream_only);
    assert(edited);
    ml_sdl_hud_bind(edited,ml_hud_format_v1);
    assert(ml_sdl_hud_draw(edited,renderer,2000000,2560,1440,116,"PyroWave",NULL)==8+2*STEP+4);
    SdlHud *offscreen = ml_sdl_hud_create(NULL,font,(int)size,timing,stream_only);
    assert(offscreen);
    ml_sdl_hud_bind(offscreen,ml_hud_format_v1);
    assert(!ml_sdl_hud_draw(offscreen,NULL,2000000,2560,1440,116,"PyroWave",NULL));
    assert(!memcmp(offscreen->pixels,edited->pixels,sizeof edited->pixels));
    assert(edited->previous.rendered==116 && edited->previous.received_mbps==464);
    M7CompactText expected = hud->compact;
    assert(!m7_hud_present(reject_rows,&hud->previous,NULL,2560,1440,116,"PyroWave",&lines,&expected));
    assert(!strcmp(expected.latency,hud->compact.latency) && lines.count==12);
    ml_sdl_hud_close(edited);
    ml_sdl_hud_close(offscreen);
    // A signed formatter sees a hosted report without changing the v1 prefix.
    M7RemoteStats report = {.window_ms=1000,.sent=100,.unusable=5};
    M7StreamLines updated;
    m7_stream_layout(&updated,&hud->previous,&report,2560,1440,116,"PyroWave",0);
    assert(m7_hud_present(ml_hud_format_v1,&hud->previous,&report,2560,1440,116,"PyroWave",&updated,&expected));
    assert(updated.count==lines.count && strstr(updated.text[5],"Remote client: 95.00 FPS | Dropped: 5.00%"));
    // Enabling swap stats must leave the entire capture row intact.
    uint32_t last_row[STEP][WIDTH];
    memcpy(last_row,&hud->pixels[15*STEP],sizeof last_row);
    assert(ml_sdl_hud_draw(hud,renderer,2250000,2560,1440,116,"PyroWave",hud)==bottom);
    assert(hud->swaps==3 && hud->presented==116 && hud->matched_swaps==3 && hud->area.w < WIDTH);
    assert(!memcmp(last_row,&hud->pixels[15*STEP],sizeof last_row));
    displayHud = (M7DisplayHud){.age_us=22000,.limit_us=34482,.recent=300,.severity={0.,3000000},.packet_median_us=6600,
                                .submit_median_us=4000,.smooth=1,.timed=1,.buffer_us=5500};
    SDL_SetRenderDrawColor(renderer,52,70,88,255);
    SDL_RenderClear(renderer);
    assert(ml_sdl_hud_draw(hud,renderer,2500000,2560,1440,116,"PyroWave",hud)==bottom);
    assert(strstr(hud->compact.policy,"Smoothness 6/120s: 99.58% | Goal: 99.50% | Display misses 1/750 | Excl. 0"));
    assert(!strstr(hud->compact.policy,"Packet age/cap"));
    assert(strstr(hud->compact.policy,"Submit-flip p50: 4.00 ms | Packet-flip p50: 6.60 ms | Tol 500 us"));
    assert(strstr(hud->compact.policy,"VRR buffer: 5.50 ms | Smooth VRR: on | Smoothness 5s: 100.00%"));
    assert(strstr(hud->compact.policy,"Pixels changed 1.00%"));
    assert(!memcmp(last_row,&hud->pixels[15*STEP],sizeof last_row));
    assert(strstr(hud->compact.latency,"5 s, OS flip") && hud->area.w < WIDTH);
    if (argc>3) assert(SDL_SaveBMP(screen,argv[3]));
    displayHud.buffer_us = -1;
    displayHud.submit_median_us = 0;
    assert(ml_sdl_hud_draw(hud,renderer,2750000,2560,1440,116,"PyroWave",hud)==bottom);
    assert(strstr(hud->compact.policy,"VRR buffer: N/A | Smooth VRR: on"));
    assert(strstr(hud->compact.policy,"Submit-flip p50: N/A"));
    assert(strstr(hud->compact.policy,"Pixels changed 1.00%"));
    displayHud = (M7DisplayHud){0};
    // A budget change alone must not inflate measured latency. Hold
    // submission fixed and move just the flips by 10 ms.
    M7PolicyStats budget = {.active=1,.applied_us=10000,.goal_ppm=995000};
    M7CompactText shifted;
    ml_timing_compact(hud->timing,2000000,&budget,NULL,NULL,4000,&shifted);
    assert(!strcmp(shifted.latency,hud->compact.latency));
    ml_timing_reset(hud->timing);
    for (unsigned i=0;i<116;i++) {
        uint64_t t=1000000+i*8620;
        M7FrameMeta delayed = {.capture_host_us=t+500000-5900};
        M7CaptureSample mapped = ml_timing_submit(hud->timing,i+1,t+2600,&delayed);
        assert(mapped.client_us == t-5900 && mapped.uncertainty_us == 210);
        assert(ml_timing_submit(NULL,i+1,t+2600,&delayed).client_us == mapped.client_us);
        if (i != 3) ml_timing_display(hud->timing,i+1,t+16600,2,1);
    }
    ml_timing_compact(hud->timing,2010000,&budget,NULL,NULL,4000,&shifted);
    assert(strstr(shifted.latency,"Capture-to-Render: median 22.5 / p95 22.5"));
    generation++;
    M7CompactText compact;
    M7PolicyStats policy = {0};
    ml_timing_compact(hud->timing,2000000,&policy,NULL,NULL,-1,&compact);
    assert(!*compact.latency);
    ml_timing_reset(hud->timing);
    M7FrameMeta meta = {.receive_us=1999400,.modeled_lead_us=5300};
    ml_timing_submit(hud->timing,300,2002600,&meta);
    ml_timing_display(hud->timing,299,2006600,2,0);
    ml_timing_compact(hud->timing,2008000,&policy,NULL,NULL,-1,&compact);
    assert(strstr(compact.latency,"Capture-to-Submit: median 8.5 / p95 8.5 / ±N/A ms"));
    ml_timing_display(hud->timing,300,2006600,2,0);
    ml_timing_compact(hud->timing,2008000,&policy,NULL,NULL,-1,&compact);
    assert(strstr(compact.latency,"Capture-to-Render: median 12.5"));
    assert(strstr(compact.latency,"modeled start, estimated flip"));
    M7FrameMeta calibrated = {.capture_host_us=2496100};
    ml_timing_submit(hud->timing,301,2003000,&calibrated);
    ml_timing_compact(hud->timing,2008000,&policy,NULL,NULL,-1,&compact);
    assert(strstr(compact.latency,"modeled start, estimated flip"));
    ml_timing_display(hud->timing,301,2009000,2,1);
    ml_timing_compact(hud->timing,2010000,&policy,NULL,NULL,-1,&compact);
    assert(strstr(compact.latency,"median 12.9") && strstr(compact.latency,"5 s, OS flip"));
    ml_timing_reset(hud->timing);
    ml_timing_submit(hud->timing,400,2002600,NULL);
    ml_timing_display(hud->timing,400,2006600,2,0);
    ml_timing_compact(hud->timing,2008000,&policy,NULL,NULL,-1,&compact);
    assert(!*compact.latency);
    // No stale GPU value in the next window, or after a session restart.
    ml_stats_decode(2102000,2100000,2101000);
    ml_stats_render(2104000,2102000,2103000,2103500,1,-1);
    M7StreamStats cpu;
    ml_stats_read(3000000,&cpu);
    assert(!cpu.gpu_draw_us);
    m7_stream_layout(&lines,&cpu,NULL,1280,720,60,"H.264",0);
    assert(!strcmp(lines.text[lines.count-2],"Frame queue / render: 1.00 / 1.00 ms"));
    SDL_SetRenderDrawColor(renderer,0,0,0,255);
    SDL_RenderClear(renderer);
    int local = ml_sdl_hud_draw(hud,renderer,3000000,2560,1440,116,"PyroWave",hud);
    assert(local > 4*STEP && local < 10*STEP && hud->area.w < WIDTH);
    if (argc>2) assert(SDL_SaveBMP(screen,argv[2]));
    // A hosted viewer replaces its loopback loss and latency. The HUD keeps its height.
    M7RemoteStats remote = {.window_ms=1000,.sent=120,.unusable=3,.repaired=2,.recoveries=1,.acknowledged=12,
                            .delivery_us=8100,.round_trip_us=3000};
    ml_stats_remote(3200000,&remote);
    M7RemoteStats current;
    ml_stats_remote_read(3199999,&current); // The report arrived during the draw.
    assert(current.window_ms==1000);
    ml_stats_remote_read(3300000,&current);
    M7StreamLines hosted;
    m7_stream_layout(&hosted,&hud->previous,&current,1280,720,60,"H.264",0);
    m7_stream_layout(&lines,&hud->previous,NULL,1280,720,60,"H.264",0);
    assert(hosted.count==lines.count);
    int loss=-1, trip=-1;
    for (unsigned i=0;i<hosted.count;i++) {
        if (!strcmp(hosted.text[i],"Remote client: 117.00 FPS | Dropped: 2.50% | Repaired: 2")) loss=i;
        else if (!strcmp(hosted.text[i],"Remote network: 3.0 ms RTT | 8.1 ms frame receipt | 1 recovered | 0 keyframe requests")) trip=i;
        else assert(!strcmp(hosted.text[i],lines.text[i]));
    }
    assert(loss>=0 && trip>loss);
    m7_stream_layout(&hosted,&hud->previous,&current,1280,720,60,"H.264",1);
    assert(strstr(hosted.text[4],"Frames dropped: remote client 2.50% | frame pacing"));
    assert(ml_sdl_hud_draw(hud,renderer,3300000,1280,720,60,"H.264",hud)>0);
    assert(!memcmp(&hud->remote,&current,sizeof current));
    remote.delivery_us = remote.round_trip_us = UINT32_MAX;
    ml_stats_remote(3400000,&remote);
    ml_stats_remote_read(3400000,&current);
    m7_stream_layout(&hosted,&hud->previous,&current,1280,720,60,"H.264",0);
    assert(strstr(hosted.text[trip],"Remote network: N/A RTT | N/A frame receipt"));
    ml_stats_remote_read(6399999,&current);
    assert(current.window_ms==1000);
    ml_stats_remote_read(6400000,&current);
    assert(!current.window_ms);
    ml_stats_remote(3050000,&remote);
    ml_stats_gpu_frame(3001000,0,0,0,2100);
    ml_stats_start(3100000,NULL);
    ml_stats_remote_read(3100000,&current);
    assert(!current.window_ms);
    ml_stats_read(4100000,&cpu);
    assert(!cpu.gpu_draw_us);
    ml_sdl_hud_close(hud);
    ml_timing_close(timing);
    SDL_DestroyRenderer(renderer);
    SDL_DestroySurface(screen);
    SDL_free(font);
    return 0;
}

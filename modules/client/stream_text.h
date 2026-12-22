#pragma once
#include <stdio.h>
#include "stream_stats.h"

// Shared classic HUD rows. Keep platform text rendering out of the collector.
typedef struct { unsigned count; char text[16][256]; } M7StreamLines;
static void m7_stream_layout(M7StreamLines *lines, const M7StreamStats *s,
                             int width, int height, unsigned fps, const char *codec,
                             int combineDrops) {
  lines->count = 0;
#define ROW(...) do { if (lines->count < 16) snprintf(lines->text[lines->count++], sizeof lines->text[0], __VA_ARGS__); } while (0)
  if (!s->duration_us) { ROW("Video stream: %dx%d %u FPS requested (Codec: %s)",width,height,fps,codec); ROW("Collecting frame statistics..."); return; }
  double rate=1000000.0/s->duration_us;
  ROW("Video stream: %dx%d %.2f FPS (Codec: %s)",width,height,(s->received+s->missing)*rate,codec);
  if (s->live) ROW("Received video: %.1f Mbps",s->received_mbps);
  else ROW("Received video: N/A (local fixture)");
  if (s->live) ROW("Incoming frame rate from network: %.2f FPS",s->received*rate);
  else ROW("Incoming frame rate from network: N/A (local fixture)");
  ROW("Rendering frame rate: %.2f FPS",s->rendered*rate);
  if (s->host_frames) ROW("Host processing latency min/max/average: %.1f/%.1f/%.1f ms",s->host_min/10.,s->host_max/10.,s->host_sum/(10.*s->host_frames));
  // Keep all counters in the 16-row Vulkan texture, even with FIFO and FSR.
  if (combineDrops) {
    char network[24]="N/A", pacing[24]="N/A";
    if (s->live && s->received+s->missing)
      snprintf(network,sizeof network,"%.2f%%",100.*s->missing/(s->received+s->missing));
    if (s->decoded) snprintf(pacing,sizeof pacing,"%.2f%%",100.*s->pacing_skips/s->decoded);
    ROW("Frames dropped: network %s | frame pacing %s",network,pacing);
  } else {
    if (s->live && s->received+s->missing) ROW("Frames dropped by your network connection: %.2f%%",100.*s->missing/(s->received+s->missing));
    else ROW("Frames dropped by your network connection: N/A");
    if (s->decoded) ROW("Frames dropped by frame pacing: %.2f%%",100.*s->pacing_skips/s->decoded);
  }
  if (s->rtt_ms) ROW("Average network latency: %u ms (variance: %u ms)",s->rtt_ms,s->variance_ms);
  else ROW("Average network latency: N/A");
  if (s->decode_samples) ROW("Average decoding time: %.2f ms (waiting for the decoder %.2f ms)",s->decode_us/(1000.*s->decode_samples),s->decode_queue_us/(1000.*s->decode_samples));
  if (s->rendered) {
    if (s->reassembly_samples) ROW("Frame reassembly: %.2f ms",s->reassembly_us/(1000.*s->reassembly_samples));
    else ROW("Frame reassembly: N/A");
    double queue = (s->after_output_us-s->render_us)/(1000.*s->rendered);
    double render = s->render_us/(1000.*s->rendered);
    if (s->gpu_draw_us) ROW("Frame queue / render: %.2f / %.2f ms | GPU draw: %.2f ms",queue,render,s->gpu_draw_us/1000.);
    else ROW("Frame queue / render: %.2f / %.2f ms",queue,render);
  }
  if (s->host_pacing_valid && s->host_pacing_percent < 100 && s->host_pacing_percent >= 99.995) ROW("Host pacing: <100%%");
  else if (s->host_pacing_valid) ROW("Host pacing: %.2f%%",s->host_pacing_percent);
  else ROW("Host pacing: N/A");
#undef ROW
}

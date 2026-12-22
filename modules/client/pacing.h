#pragma once
#include "pacing_provider.h"
#ifdef __cplusplus
extern "C" {
#endif
void ml_pace_graph_width(int pixels);
Policy *ml_pace_open(int fps,int refresh, int adaptive, int scheduled, int vsync, int fixed_options, const int32_t *settings);
void ml_pace_capture_reader(Policy *, M7CaptureClockReader);
void ml_pace_capture_stats(Policy *, uint64_t now, M7CaptureStats *);
int ml_pace_capture_stats_with_window(Policy *, uint64_t now, M7CaptureStats *, M7CaptureWindow *);
void ml_pace_close(Policy *);
void ml_pace_reset(Policy *);
uint64_t ml_pace_plan(Policy *, const M7FrameMeta *, uint64_t, uint64_t,
                      int *);
uint64_t ml_pace_plan_with_proposal(Policy *, const M7FrameMeta *, uint64_t, uint64_t,
                                   int *, const M7TimingProposalV1 *);
void ml_pace_timed_ready(Policy *, uint64_t id, uint64_t decodeEnd, uint64_t ready,
                         uint64_t displayLead, uint64_t observed);
void ml_pace_gpu_service(Policy *, uint64_t decode, uint64_t draw, uint64_t observed);
uint64_t ml_pace_queue_horizon(Policy *, uint64_t now);
void ml_pace_prepared(Policy *, uint64_t start, uint64_t finish);
void ml_pace_commit(Policy *, uint64_t, uint64_t, int, int, uint64_t);
void ml_pace_feedback(Policy *, uint64_t, uint64_t, uint32_t, uint32_t,
                      uint64_t);
void ml_pace_displayed(Policy *, uint64_t id, uint64_t display_us, uint64_t now);
uint64_t ml_pace_timed_slot(Policy *);
uint64_t ml_pace_intended_interval(Policy *);
int ml_pace_score(Policy *, uint64_t now, M7PacingScore *);
void ml_pace_snapshot(Policy *, uint64_t now, M7PolicyStats *, char *text, size_t size);
void ml_pace_effective_plan(Policy *, M7PolicyStats *);
void ml_pace_repaint_stats(Policy *, M7RepaintStats *);
int ml_pace_repair_needed(Policy *);
unsigned ml_pace_points(Policy *,uint64_t now,M7GraphFrame *,unsigned capacity);
void ml_pace_disjoint(Policy *);
const void *ml_pace_capture_graph(Policy *,uint64_t now);
int ml_pace_draw_graph(const void *snapshot,const M7GraphCanvas *);
#ifdef __cplusplus
}
#endif

// Exercise the submit-only tracker even when no compositor SDK is installed.
#include <assert.h>
#include "../wayland_feedback.c"
#include "pacing_behind.c"

uint64_t ml_frame_clock(void) { return 100000; }
static unsigned opened, planned, prepared_count, committed, reset, closed;

static Policy *open_x11(int fps, int hz, int adaptive, int scheduled, int vsync,
                        int flags, const int32_t *settings)
{
    assert(fps == 60 && hz == 120 && !scheduled);
    assert(adaptive == !!settings[0]);
    assert(vsync == !adaptive && flags == (vsync ? M7_FIXED_PACING : 0));
    ++opened;
    return (Policy *)&policy;
}

static uint64_t plan_x11(Policy *p, const M7FrameMeta *frame, uint64_t decoded,
                         uint64_t now, int *latched)
{
    assert(p == (Policy *)&policy && frame->tags[0] == 12 && decoded == 98000 && now == 100000);
    *latched = 1;
    return ++planned % 2 ? now + 5000 : UINT64_MAX;
}

static void prepared_x11(Policy *p, uint64_t begin, uint64_t end)
{
    assert(p == (Policy *)&policy && begin == 99000 && end == 100000);
    ++prepared_count;
}

static void commit_x11(Policy *p, uint64_t id, uint64_t submit, int ok, int latch, uint64_t target)
{
    assert(p == (Policy *)&policy && id == 7 && submit == 104000);
    assert(ok && latch == 1 && target == 105000);
    ++committed;
}

static void snapshot_x11(Policy *p, uint64_t now, M7PolicyStats *out, char *text, size_t cap)
{
    assert(p == (Policy *)&policy && now == 110000 && !text && !cap);
    out->samples = committed;
}

static unsigned x11_points(Policy *p, uint64_t now, M7GraphFrame *points, unsigned capacity)
{
    assert(p == (Policy *)&policy && now == 110000 && capacity >= 2);
    points[0] = (M7GraphFrame){.frame=7,.submitted_us=102000,.buffer_us=1};
    points[1] = (M7GraphFrame){.frame=7,.submitted_us=104000,.buffer_us=3500,
                               .network_offset_us=-25,.valid=1,.display_kind=1,.display_interval_us=123};
    return 2;
}

static void reset_x11(Policy *p) { assert(p == (Policy *)&policy); ++reset; }
static void close_x11(Policy *p) { assert(p == (Policy *)&policy); ++closed; }
static void unexpected_feedback(Policy *p, uint64_t a, uint64_t b, uint32_t c, uint32_t d, uint64_t e)
{
    (void)p; (void)a; (void)b; (void)c; (void)d; (void)e; abort();
}
static void unexpected_display(Policy *p, uint64_t a, uint64_t b, uint64_t c)
{
    (void)p; (void)a; (void)b; (void)c; abort();
}

int main(void)
{
    M7PacingV1 api = *m7_get_pacing_v1();
    api.open = open_x11;
    api.close = close_x11;
    api.reset = reset_x11;
    api.plan = plan_x11;
    api.prepared = prepared_x11;
    api.commit = commit_x11;
    api.snapshot = snapshot_x11;
    api.points = x11_points;
    api.feedback = unexpected_feedback;
    api.displayed = unexpected_display;
    M7FrameMeta frame = {.tags={12, 1500, 1, 0}};
    for (int adaptive=0; adaptive<=1; ++adaptive) {
        int32_t settings[6] = {adaptive, 1000, 9950, 120, 500, 1};
        assert(!ml_x11_pacing_open(120, 60, 0, 0, settings, NULL));
        struct tracker *t = ml_x11_pacing_open(120, 60, !adaptive, !adaptive, settings, &api);
        assert(t);
        assert(!ml_feedback_enable_logging(t));
        assert(ml_feedback_plan(t, &frame, 98000, 99000, 0, 0, 0, 0, 0) == 105000);
        ml_feedback_request(t, 7);
        ml_feedback_commit(t, 7, 104000, 0);
        ml_feedback_poll_stats(t, NULL);
        M7PolicyStats stats = {0};
        M7RepaintStats repaint = {0};
        M7PacingScore score = {0};
        int32_t flip = -1;
        assert(!ml_feedback_snapshot(t, 110000, &stats, &flip, &repaint, &score));
        assert(stats.samples == committed && flip == -1 && !score.display && !score.matched);
        assert(!ml_feedback_display_pacing(t).presented);
        M7GraphFrame point = {.frame=7,.submitted_us=104000};
        ml_feedback_annotate(t,110000,&point,1);
        assert(point.buffer_us==3500 && point.network_offset_us==-25 && point.valid==1);
        assert(!point.display_kind && !point.display_interval_us);
        // Reject a deadline outside the host's bounded queue horizon.
        assert(!ml_feedback_plan(t, &frame, 98000, 99000, 0, 0, 0, 0, 0));
        ml_feedback_suspend(t);
        ml_feedback_close(t);
    }
    assert(opened == 2 && planned == 4 && prepared_count == 4 && committed == 2 && reset == 2 && closed == 2);
}

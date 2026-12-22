#pragma once
#include "policy_stats.h"
#include <stdio.h>

// Use the threshold-aware published score, including cases where
// ordinary two-decimal rounding would announce a goal we have not reached.
static inline void m7_pacing_percent(char out[16], const M7PolicyStats *p, const M7PacingScore *s) {
    if (s && s->window_us) {
        if (!s->eligible) { snprintf(out,16,"collecting"); return; }
        const double pct = p->quality_ppm/10000.;
        if (s->failed && pct >= 99.995) snprintf(out,16,"<100%%");
        else if (p->quality_ppm < p->goal_ppm && pct+0.005 >= p->goal_ppm/10000.)
            snprintf(out,16,"<%.2f%%",p->goal_ppm/10000.);
        else snprintf(out,16,"%.2f%%",pct);
    } else if (!p->evaluated_us) snprintf(out,16,"collecting");
    else if (p->quality_ppm >= 999950 && p->quality_ppm < 1000000)
        snprintf(out,16,"<100%%");
    else snprintf(out,16,"%.2f%%",p->quality_ppm/10000.);
}

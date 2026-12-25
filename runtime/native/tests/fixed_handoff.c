#include "../fixed_handoff.h"
#include <assert.h>
int main(void) {
    const uint64_t origin = 3000000, period = 8333;
    M7FixedHandoff h = {42, origin, 0};
    assert(!m7_handoff_confirm(&h, 41, origin+period, origin+period));
    assert(!m7_handoff_confirm(&h, 43, origin+period, origin+period));
    assert(!m7_handoff_confirm(&h, 42, origin-1, origin));
    assert(!m7_handoff_confirm(&h, 42, origin+period, origin));
    assert(!m7_handoff_confirm(&h, 42, origin+period, origin+period+100000));
    assert(h.pending == 42); // none of these observations can reopen the gate
    assert(m7_handoff_confirm(&h, 42, origin+period, origin+period+300));
    assert(!h.pending && h.flip == origin+period);
    uint64_t cutoff = h.flip + period - 1000;
    assert(m7_handoff_refresh(h.flip, period, cutoff) == h.flip+period);
    assert(m7_handoff_refresh(h.flip, period, cutoff+1) == h.flip+2*period);
    assert(m7_handoff_eligibility(h.flip+period,period) == h.flip+period-period/3);
    assert(!m7_handoff_eligibility(0,period));
    assert(!m7_handoff_refresh(h.flip, period, h.flip+100000));
    assert(!m7_handoff_refresh(0, period, cutoff));
}

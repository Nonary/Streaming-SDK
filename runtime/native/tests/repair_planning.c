// Exercise the same dispatch used by DXGI, with an independent pacing policy.
#include "../repair_planning.h"
#include <assert.h>

struct Policy {
  unsigned calls;
  M7FrameMeta frame;
  M7TimingProposalV1 proposal;
  int decline;
};

static uint64_t plan(Policy *p, const M7FrameMeta *frame, uint64_t decoded, uint64_t now, int *latch) {
  assert(decoded == 9900 && now == 10000);
  ++p->calls;
  p->frame = *frame;
  p->proposal = (M7TimingProposalV1){0};
  *latch = 1;
  return 12000;
}

static uint64_t propose(Policy *p, const M7FrameMeta *frame, uint64_t decoded, uint64_t now,
                        int *latch, const M7TimingProposalV1 *proposal) {
  uint64_t target = plan(p, frame, decoded, now, latch);
  assert(proposal->size >= sizeof(*proposal) && proposal->flags);
  p->proposal = *proposal;
  return !p->decline && (proposal->flags & M7_TIMING_CADENCE) ? proposal->target_us : target;
}

int main(void) {
  M7PacingV1 api = {.size = sizeof(api), .plan = plan, .plan_with_proposal = propose};
  Policy p = {0};
  M7FrameMeta m = {.tags = {1, 90, 1, 0}, .capture_host_us = 123, .modeled_lead_us = 456};
  int latch = 0;
  M7RepairScheduleV1 s = {9900, 8333, 16667, 16000};
  // RTP zero is a real phase on wrap. Original capture metadata survives.
  assert(m7_plan_repair(&api, &p, &m, 9900, 10000, &latch, 1, 0, 8333, &s) == 16000);
  assert(p.calls == 1 && latch && p.frame.tags[1] == 90 && p.frame.capture_host_us == 123);
  assert(p.proposal.flags == (M7_TIMING_CADENCE | M7_TIMING_RECONSTRUCTED));
  assert(!p.proposal.intended_rtp && p.proposal.source_period_us == 16667 && s.source_period_us == 16667);
  // A replacement pacer can decline the schedule without a second plan.
  p.decline = 1;
  assert(m7_plan_repair(&api, &p, &m, 9900, 10000, &latch, 0, 97, 8333, &s) == 12000);
  assert(p.calls == 2 && p.proposal.flags == M7_TIMING_CADENCE && !p.proposal.intended_rtp && !s.source_period_us);
  s.source_period_us = 8333;
  assert(m7_plan_repair(&api, &p, &m, 9900, 10000, &latch, 1, 97, 8333, &s) == 12000);
  assert(p.calls == 3 && p.proposal.flags == M7_TIMING_RECONSTRUCTED && !p.proposal.target_us);
  assert(p.proposal.intended_rtp == 97 && !p.proposal.source_period_us);
  for (int i = 0; i < 5; ++i) {
    s.target_us = i == 0 ? 10000 : i == 1 ? 50001 : 16000;
    s.source_period_us = i == 2 ? 25001 : 16667;
    int result = i == 3 ? -1 : i == 4 ? 2 : 0;
    assert(m7_plan_repair(&api, &p, &m, 9900, 10000, &latch, result, 97, 8333, &s) == 12000);
    assert(!p.proposal.flags && !s.source_period_us);
  }
  // Short tables must never invoke the tail, even with a non-null address.
  api.size = offsetof(M7PacingV1, plan_with_proposal);
  s.source_period_us = 16667;
  assert(m7_plan_repair(&api, &p, &m, 9900, 10000, &latch, 1, 97, 8333, &s) == 16000);
  assert(p.calls == 9 && !p.proposal.flags && p.frame.tags[1] == 97);
  assert(!p.frame.capture_host_us && !p.frame.modeled_lead_us && s.source_period_us == 16667);
  assert(m.tags[1] == 90 && m.capture_host_us == 123 && m.modeled_lead_us == 456);
}

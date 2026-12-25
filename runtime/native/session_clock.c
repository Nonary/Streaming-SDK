// Probe and presentation use the same absolute monotonic clock, including QPC
// on Windows.
#include "capture_clock.h"
#include "capture_tracker.h"
#ifdef _WIN32
#include <windows.h>
static SRWLOCK gate = SRWLOCK_INIT;
#define LOCK() AcquireSRWLockExclusive(&gate)
#define UNLOCK() ReleaseSRWLockExclusive(&gate)
#else
#include <pthread.h>
static pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
#define LOCK() pthread_mutex_lock(&gate)
#define UNLOCK() pthread_mutex_unlock(&gate)
#endif
static CAPTURE_CLOCK_TRACKER tracker;
extern uint64_t ml_frame_clock(void);
void ml_capture_clock_reset(void) {
  LOCK();
  captureClockReset(&tracker);
#if defined(__linux__) && defined(M7_STATIC_PYRO)
  extern void ml_reset_video_started(void);
  ml_reset_video_started();
#endif
  UNLOCK();
}
int ml_clock_probe(uint64_t now) {
  LOCK();
  int ready = captureClockBeginProbe(&tracker, now);
  UNLOCK();
  return ready;
}
void ml_clock_reply(uint64_t t0, uint64_t t1, uint64_t t2, uint64_t t3) {
  LOCK();
  captureClockAccept(&tracker, t0, t1, t2, t3);
  UNLOCK();
}
int ml_capture_clock(uint64_t host, M7CaptureClock *out) {
  LOCK();
  VsClockEstimate tick = {0};
  int ready = captureClockSelect(&tracker, ml_frame_clock(), host, &tick);
  if (ready)
    *out = (M7CaptureClock){tick.offsetUs, tick.uncertaintyUs, tick.generation};
  UNLOCK();
  return ready;
}

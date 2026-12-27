// Benchmark only. Wraps CAMetalLayer's nextDrawable so that every variant is
// measured the same way: how long acquisition blocked, and when each drawable
// actually reached the display (0 when the system never showed it).
#import <Metal/Metal.h>
#import <QuartzCore/QuartzCore.h>
#import <objc/runtime.h>
#include <mach/mach.h>
#include <mach/mach_time.h>
#include <mach/thread_policy.h>
#include <pthread/qos.h>
#include <stdatomic.h>
#include <time.h>

enum { SLOTS = 200000 };
typedef struct { uint64_t acquired, blocked, shown; } Drawable;
static Drawable drawables[SLOTS];
static _Atomic uint64_t acquired_count, handled_count;
static id<CAMetalDrawable> (*original)(id, SEL);

static id<CAMetalDrawable> next_drawable(id self, SEL command) {
  uint64_t begin = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
  id<CAMetalDrawable> drawable = original(self, command);
  uint64_t end = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
  uint64_t slot = atomic_fetch_add(&acquired_count, 1);
  if (slot < SLOTS) {
    drawables[slot].acquired = end;
    drawables[slot].blocked = end - begin;
    [drawable addPresentedHandler:^(id<MTLDrawable> d) {
      drawables[slot].shown = (uint64_t)(d.presentedTime * 1e9);
      atomic_fetch_add(&handled_count, 1);
    }];
  }
  return drawable;
}
void ml_bench_watch_drawables(void) {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    Method method = class_getInstanceMethod([CAMetalLayer class], @selector(nextDrawable));
    original = (void *)method_setImplementation(method, (IMP)next_drawable);
  });
}
uint64_t ml_bench_drawables(const Drawable **out, uint64_t *handled) {
  *out = drawables;
  *handled = handled_count;
  uint64_t n = acquired_count;
  return n < SLOTS ? n : SLOTS;
}

// 0 default, 1 user-interactive, 2 utility, 3 background, 4 real time.
int32_t ml_bench_schedule(int32_t kind, uint64_t period_ns, uint64_t work_ns) {
  static const qos_class_t classes[] = {0, QOS_CLASS_USER_INTERACTIVE, QOS_CLASS_UTILITY,
                                        QOS_CLASS_BACKGROUND};
  if (kind == 0) return 0;
  if (kind < 4) return pthread_set_qos_class_self_np(classes[kind], 0);
  mach_timebase_info_data_t base;
  mach_timebase_info(&base);
  thread_time_constraint_policy_data_t policy = {
      .period = (uint32_t)(period_ns * base.denom / base.numer),
      .computation = (uint32_t)(work_ns * base.denom / base.numer),
      .constraint = (uint32_t)(period_ns * base.denom / base.numer),
      .preemptible = 1,
  };
  thread_port_t self = mach_thread_self();
  kern_return_t result = thread_policy_set(self, THREAD_TIME_CONSTRAINT_POLICY,
      (thread_policy_t)&policy, THREAD_TIME_CONSTRAINT_POLICY_COUNT);
  mach_port_deallocate(mach_task_self(), self);
  return result;
}
int32_t ml_bench_qos(void) { return (int32_t)qos_class_self(); }

// Sleeps to just short of the deadline, then spins for the rest.
void ml_bench_wait_until(uint64_t uptime_ns, uint64_t spin_ns) {
  mach_timebase_info_data_t base;
  mach_timebase_info(&base);
  uint64_t now = clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
  if (now + spin_ns < uptime_ns)
    mach_wait_until((uptime_ns - spin_ns) * base.denom / base.numer);
  while (clock_gettime_nsec_np(CLOCK_UPTIME_RAW) < uptime_ns) {}
}

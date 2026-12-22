#pragma once
#include <cstdint>
#include <condition_variable>
#include <mutex>
#include <thread>

// One job borrows the queue and private presentation tracker. The worker
// never pumps SDL or touches the default Wayland queue. finish() returns
// ownership before another Vulkan operation, resize or teardown.
class PresentWorker {
  using Clock = uint64_t (*)();
  using Gate = uint64_t (*)(void *);
  Gate gate{};
  void *tracker{};
  using Present = int (*)(void *, uint64_t, Clock, uint64_t &);
  std::mutex mutex;
  std::condition_variable cv;
  std::thread thread;
  enum State { Idle, Pending, Finished, Stop } state = Idle;
  uint64_t target{}, submitted{};
  int result{};
  void run(Clock clock, Present present, void *display) {
    std::unique_lock lock(mutex);
    for (;;) {
      cv.wait(lock, [&] { return state == Pending || state == Stop; });
      if (state == Stop) return;
      lock.unlock();
      const auto deadline = gate ? gate(tracker) : target;
      uint64_t stamp = 0;
      int status = -1;
      try {
        status = present(display, deadline, clock, stamp);
      } catch (...) {
        // Transfer the failure to the viewer, which owns SDL's error state.
      }
      lock.lock();
      target = deadline;
      submitted = stamp;
      result = status;
      state = Finished;
      cv.notify_one();
    }
  }
public:
  void start(Clock clock, Present present, void *display) {
    if (!thread.joinable())
      thread = std::thread(&PresentWorker::run, this, clock, present, display);
  }
  bool enqueue(uint64_t deadline, Gate release, void *context) {
    std::lock_guard lock(mutex);
    if (!thread.joinable() || state != Idle) return false;
    target = deadline;
    gate = release;
    tracker = context;
    state = Pending;
    cv.notify_one();
    return true;
  }
  int finish(uint64_t &stamp, uint64_t &deadline) {
    std::unique_lock lock(mutex);
    if (state == Idle) return -1;
    cv.wait(lock, [&] { return state == Finished; });
    stamp = submitted;
    deadline = target;
    state = Idle;
    return result;
  }
  void stop() {
    if (!thread.joinable()) return;
    uint64_t stamp, deadline;
    finish(stamp, deadline);
    {
      std::lock_guard lock(mutex);
      state = Stop;
      cv.notify_one();
    }
    thread.join();
    state = Idle;
  }
  ~PresentWorker() { stop(); }
};

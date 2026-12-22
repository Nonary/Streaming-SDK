#pragma once
#include <algorithm>
#include <cstdint>

namespace Vrr13 {
// Limit only voluntary recovery. Compare the *whole* requested delay with
// the last accepted budget, and the proposed slot with the last interval.
// The nominal slot already contains the current host gap, input reserve
// and signed cadence correction. Never count any of them twice.
inline uint64_t limitBufferStep(uint64_t nominal, uint64_t input, int64_t smoothing,
                                uint64_t recovery, uint64_t previousBuffer,
                                uint64_t previousSlot, uint64_t previousGap, uint64_t tolerance)
{
    const int64_t sameGap = int64_t(previousSlot) - int64_t(nominal) + int64_t(previousGap);
    const int64_t sameBuffer = int64_t(previousBuffer) - int64_t(input) - smoothing;
    const int64_t band = int64_t(tolerance);
    const int64_t low = std::max<int64_t>(0, sameBuffer-band);
    const int64_t high = std::max<int64_t>(0, sameBuffer+band);
    // A large host hitch cannot be repaired by creating a matching hitch
    // on the next frame. Only reduce an adjustment towards neutral.
    const int64_t neutral = std::clamp(sameBuffer, low, high);
    const int64_t desired = std::clamp(int64_t(recovery), low, high);
    const int64_t paced = std::clamp(desired,sameGap-band,sameGap+band);
    return uint64_t(std::clamp(paced,std::min(neutral,desired),std::max(neutral,desired)));
}
}

#pragma once
#include <algorithm>
#include <cassert>
#include <cmath>
#include <cstdint>
#include <deque>

// Independently verify duration-weighted severity and raw exceedance counts.
struct HandoffReference {
    struct Pair { uint64_t at; bool missed; };
    struct Cost { uint64_t at, gap; double penalty; };
    std::deque<Cost> costs;
    uint64_t previous = 0, elapsed = 0, misses = 0;
    double penalty = 0;
    std::deque<Pair> pairs;
    void record(uint64_t at, uint64_t intended, uint64_t tolerance, uint64_t history = 300000000) {
        if (!at || at<=previous) return;
        const auto gap = previous ? at - previous : 0;
        if (gap && intended) {
            const bool miss = std::max(gap,intended)-std::min(gap,intended)>tolerance;
            pairs.push_back({at,miss});
            misses += miss;
        }
        if (previous && at > previous && intended) {
            const auto error = std::max(gap,intended)-std::min(gap,intended);
            const auto loss = gap * std::min(1.,double(error-std::min(error,tolerance))/intended);
            costs.push_back({at,gap,loss});
            penalty += loss;
            elapsed += gap;
        }
        previous = at;
        expire(at,history);
    }
    void expire(uint64_t at,uint64_t history) {
        while (!pairs.empty() && pairs.front().at+history <= at) {
            misses -= pairs.front().missed;
            pairs.pop_front();
        }
        while (!costs.empty() && costs.front().at+history <= at) {
            const auto& p = costs.front();
            elapsed -= p.gap;
            penalty -= p.penalty;
            costs.pop_front();
        }
    }
    uint64_t ppm() const {
        assert(elapsed);
        return std::llround(1000000*(1-penalty/elapsed));
    }
};

#pragma once

#include <algorithm>
#include <string_view>

namespace display_helper::v2 {
  inline bool ascii_equal(std::string_view left, std::string_view right) {
    const auto lower = [](char c) { return c >= 'A' && c <= 'Z' ? c + ('a' - 'A') : c; };
    return std::ranges::equal(left, right, [&](char a, char b) { return lower(a) == lower(b); });
  }
}

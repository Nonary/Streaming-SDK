#!/bin/sh
# Each public header must work without include paths from a Tsuki checkout.
set -eu
cd "$(dirname "$0")"
for header in include/*.h include/pyro/*.h; do
    printf '#include "%s"\n' "${header#include/}" | "${CC:-cc}" -Iinclude -std=c11 -Werror -x c -fsyntax-only -
    printf '#include "%s"\n' "${header#include/}" | "${CXX:-c++}" -Iinclude -std=c++17 -Werror -x c++ -fsyntax-only -
done
for example in examples/levels.c examples/pacing/cushion.c examples/draw/pattern.c; do
    "${CC:-cc}" -Iinclude -std=c11 -Wall -Wextra -Werror -fsyntax-only "$example"
done

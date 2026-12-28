#!/usr/bin/env bash
# One SDL per process: no built binary or module may link SDL 2, and no source
# or workflow may still ask for it. A binary that cannot be read fails too.
#
#     scripts/check-one-sdl.sh BUILD_DIRECTORY...
#     scripts/check-one-sdl.sh --self-test
#
# Needs objdump, and otool for Mach-O. Exit 0 when clean, 1 otherwise.
set -u

# Prints what a binary links. 0 for a binary that was read, 1 for one that
# could not be, 2 for a file that is not a binary.
links() {
  local file=$1 magic names
  [ -r "$file" ] || return 1
  magic=$(od -An -N8 -tx1 "$file" | tr -d ' \n') || return 1
  case $magic in
    cffaedfe* | cefaedfe*) ;;
    cafebabe000000[01]?) ;; # universal; Java classes have a larger number here
    7f454c46* | 4d5a*) ;;
    *) return 2 ;;
  esac
  # objdump rejects damaged files. otool reports success for them.
  names=$(LC_ALL=C objdump -p "$file" 2>/dev/null) || return 1
  case $magic in
    7f454c46*)
      awk '$1 == "NEEDED" { print $2 }' <<<"$names"
      # Also what those libraries pull in, where this system can load the file.
      if [ "$(uname -s)" = Linux ]; then
        ldd "$file" 2>/dev/null | awk '{ print $1 }'
      fi
      ;;
    4d5a*) sed -n 's/^[[:space:]]*DLL Name: //p' <<<"$names" ;;
    *)
      names=$(otool -L "$file") || return 1
      grep -v ':$' <<<"$names"
      ;;
  esac
  return 0
}

binaries() {
  local list file found status bad=0 checked=0
  list=$(mktemp) || return 1
  if ! find "$@" -type f ! -name '*.o' ! -name '*.obj' -print0 >"$list"; then
    echo "cannot search $*"
    bad=1
  fi
  while IFS= read -r -d '' file; do
    found=$(links "$file")
    status=$?
    case $status in
      2) continue ;;
      0) ;;
      *)
        echo "cannot read: $file"
        bad=1
        continue
        ;;
    esac
    checked=$((checked + 1))
    if found=$(grep -i 'SDL2' <<<"$found"); then
      echo "links SDL 2: $file"
      echo "$found"
      bad=1
    fi
  done <"$list"
  rm -f "$list"
  if [ "$checked" -eq 0 ]; then
    echo "no binaries under $*"
    bad=1
  fi
  [ "$bad" -eq 0 ] && echo "one-sdl: $checked binaries name no SDL 2"
  return "$bad"
}

sources() {
  local root found status
  root=$(cd "$(dirname "$0")/.." && pwd) || return 1
  found=$(git -C "$root" grep -nIE '<SDL\.h>|SDL2/|pkg-config[^|]*sdl2|"sdl2"' -- \
    . ':(exclude)scripts/check-one-sdl.sh' ':(exclude)*.md')
  status=$?
  case $status in
    1) echo "one-sdl: the sources name no SDL 2" ;;
    0)
      echo "SDL 2 still named in sources:"
      echo "$found"
      return 1
      ;;
    *)
      echo "git grep failed"
      return 1
      ;;
  esac
}

self_test() {
  local work cc name shared library failed=0
  work=$(mktemp -d) || return 1
  cc=${CC:-cc}
  case $(uname -s) in
    Darwin) shared=(-dynamiclib) library=libSDL2.dylib ;;
    Linux) shared=(-shared -fPIC) library=libSDL2-2.0.so.0 ;;
    *) shared=(-shared) library=SDL2.dll ;;
  esac
  mkdir "$work/clean" "$work/linked" "$work/lib"
  echo 'int main(void) { return 0; }' >"$work/main.c"
  echo 'int two(void) { return 2; }' >"$work/two.c"
  echo 'int two(void); int main(void) { return two(); }' >"$work/uses.c"
  "$cc" "$work/main.c" -o "$work/clean/program" &&
    "$cc" "${shared[@]}" "$work/two.c" -o "$work/lib/$library" &&
    "$cc" "$work/uses.c" "$work/lib/$library" -o "$work/linked/program" ||
    { echo "self-test: cannot build with $cc"; rm -rf "$work"; return 1; }
  echo 'not a binary, though it names SDL2' >"$work/clean/notes.txt"

  expect() { # status, description, directory
    local status=0
    binaries "$3" >"$work/out" 2>&1 || status=1
    if [ "$status" -ne "$1" ]; then
      echo "self-test failed: $2: exit $status, want $1"
      cat "$work/out"
      failed=1
    fi
  }
  expect 0 "a clean directory" "$work/clean"
  expect 1 "a program linking SDL 2" "$work/linked"
  for name in 'MZ' '\177ELF' '\317\372\355\376' truncated; do
    mkdir "$work/bad"
    cp "$work/clean/program" "$work/bad/program"
    if [ "$name" = truncated ]; then
      head -c 100 "$work/clean/program" >"$work/bad/broken"
    else
      printf "$name" >"$work/bad/broken"
    fi
    expect 1 "a broken binary ($name)" "$work/bad"
    rm -rf "$work/bad"
  done
  mkdir "$work/empty"
  expect 1 "a directory without binaries" "$work/empty"
  rm -rf "$work"
  [ "$failed" -eq 0 ] && echo "one-sdl: self-test passed"
  return "$failed"
}

if [ "${1:-}" = --self-test ]; then
  self_test
  exit
fi
[ $# -ge 1 ] || { echo "usage: $0 BUILD_DIRECTORY... | --self-test" >&2; exit 1; }
for dir in "$@"; do
  [ -d "$dir" ] || { echo "not a directory: $dir" >&2; exit 1; }
done
result=0
binaries "$@" || result=1
sources || result=1
exit "$result"

#!/bin/sh
# The on-screen frame-time runs. Leave the Mac idle, unlocked and with its screen on.
# usage: pacing.sh confirm|main120|main60|sweep|stall
# Results go to $BENCH_WORK/pacing-NAME. Finished runs are kept, so rerun to resume.
set -eu
cd "$(dirname "$0")"
RT=sched=realtime:wait=precise
run() { caffeinate -d python3 -B pacing.py "$@"; }
case ${1:-} in
confirm) # final settings, five runs each. "fixed" is the result in frame-pacing.md
  run pacing-confirm 5 8 4k120 F:F M:M "fixed:M:${RT}:hold-us=5300" "fast:M:${RT}:hold-us=5000:burn-us=2500"
  run pacing-confirm 5 8 1440p120 F:F M:M "fixed:M:${RT}:hold-us=3600" "fast:M:${RT}:hold-us=2900:burn-us=2500";;
main120) # first on-screen comparison, with the longer holds and the core placement test
  for m in "4k120 7000" "1440p120 4400"; do set -- $m
    run pacing-main 5 8 "$1" F:F M:M X:X Mburn:M:burn-us=2500 "Mrt:M:${RT}" "Mfix:M:${RT}:hold-us=$2" "Frt:F:${RT}" "Ffix:F:${RT}:hold-us=$2"; done;;
main60)
  for m in "4k60 8600" "1440p60 7300"; do set -- $m
    run pacing-main 3 10 "$1" F:F M:M "Mfix:M:${RT}:hold-us=$2" "Ffix:F:${RT}:hold-us=$2"; done;;
sweep) # how short the hold can be
  R="M:${RT}"
  run pacing-sweep 3 7 4k120 F:F M:M "h59:${R}:hold-us=5900" "h53:${R}:hold-us=5300" "b10h50:${R}:hold-us=5000:burn-us=1000" "b25h50:${R}:hold-us=5000:burn-us=2500" "b25h43:${R}:hold-us=4300:burn-us=2500"
  run pacing-sweep 3 7 1440p120 F:F M:M "h40:${R}:hold-us=4000" "h36:${R}:hold-us=3600" "b10h34:${R}:hold-us=3400:burn-us=1000" "b25h34:${R}:hold-us=3400:burn-us=2500" "b25h29:${R}:hold-us=2900:burn-us=2500";;
stall) # 10 minutes per version
  run pacing-stall 4 150 4k120 M:M X:X "fixed:M:${RT}:hold-us=5300";;
*) sed -n '2,4p' "$0"; exit 2;;
esac

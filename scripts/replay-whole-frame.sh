#!/usr/bin/env bash
# Build the offline simulator against the production Wayland adapter.
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
if [[ -z ${SOOKI_REPLAY_PLUGIN:-} ]]; then
    cmake -S "$repo/modules/client/core-vrr" -B "$scratch/plugin" -DCMAKE_BUILD_TYPE=Release >&2
    cmake --build "$scratch/plugin" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-4}" >&2
    export SOOKI_REPLAY_PLUGIN="$scratch/plugin/core.vrr.so"
fi
for name in presentation-time commit-timing; do
    xml="$repo/runtime/native/protocols/$name.xml"
    if [[ $name == commit-timing ]]; then xml="$repo/runtime/native/protocols/commit-timing-v1.xml"; fi
    wayland-scanner client-header "$xml" "$scratch/$name-client.h"
    wayland-scanner private-code "$xml" "$scratch/$name.c"
done
pkg-config --print-errors --exists 'sdl3 >= 3.4.0'
read -r -a flags <<< "$(pkg-config --cflags sdl3 wayland-client)"
cc -O2 -Wall -Wextra -Werror -I"$scratch" "${flags[@]}" -c "$repo/runtime/native/tests/whole_frame_replay.c" -o "$scratch/adapter.o"
cc -c "$scratch/presentation-time.c" -o "$scratch/presentation.o"
cc -c "$scratch/commit-timing.c" -o "$scratch/timing.o"
libs=()
for flag in $(pkg-config --libs sdl3); do libs+=(-C "link-arg=$flag"); done
rustc --edition 2024 -O --cfg pacing "$repo/scripts/replay-whole-frame.rs" -o "$scratch/replay" \
    -C link-arg="$scratch/adapter.o" -C link-arg="$scratch/presentation.o" -C link-arg="$scratch/timing.o" \
    -C link-arg=-lwayland-client "${libs[@]}" -C link-arg=-ldl
# The strict CLI requires both perfect original pacing and perfect FSR
# motion. Check scored handoff coverage separately from replacement flips.
check_timing() {
    awk -F, -v perfect_hud="${1:-0}" '
        {print}
        NR==1 {for (i=1; i<=NF; i++) col[$i]=i; next}
        # The generated fixed-rate cases have an independent ground truth.
        # A game spike may otherwise move the RTP and flip by the same amount.
        $(col["nominal_misses"]) {
            print $1 " outside nominal frame interval: " $(col["nominal_misses"]) >"/dev/stderr"
            failed++; next
        }
        !$(col["pairs"]) || $(col["misses"]) || $(col["early"]) || $(col["late"]) ||
        $(col["gaps"]) || $(col["pairs"]) != $(col["originals"]) + $(col["swaps"]) - 1 ||
        $(col["pairs"]) != $(col["ordinary_pairs"]) + $(col["into_swap_pairs"]) + $(col["recovery_pairs"]) ||
        !$(col["flip_evaluated_us"]) || $(col["flip_motion_misses"]) != 0 ||
        $(col["longest_clean_us"]) != $(col["flip_evaluated_us"]) ||
        $(col["queue_drops"]) || $(col["hitches"]) || !$(col["evaluated_us"]) ||
        !$(col["worst_scored_hud_ppm"]) || !$(col["modeled_hud_ppm"]) ||
        (perfect_hud && ($(col["modeled_hud_ppm"])!=1000000 ||
                         $(col["worst_scored_hud_ppm"])!=1000000)) {failed++}
        END {
            if (NR<2) {print "No scored scenarios" >"/dev/stderr"; exit 1}
            scope = perfect_hud ? "motion and original pacing" : "motion"
            print failed+0 " of " NR-1 " scenarios failed the 100% " scope " check" >"/dev/stderr"
            if (failed) exit 1
        }'
}
if [[ ${1:-} == --require-perfect ]]; then
    shift
    "$scratch/replay" "$@" | check_timing 1
elif [[ ${1:-} == --self-test ]]; then
    unset SOOKI_REPLAY_BASELINE SOOKI_REPLAY_FPS SOOKI_REPLAY_SMOOTH SOOKI_REPLAY_POLL SOOKI_REPLAY_DISPLAY
    for profile in 60:120 90:120 116:120 120:144 144:165; do
        fps=${profile%:*}
        awk -v fps="$fps" -v hz="${profile#*:}" -f "$repo/scripts/whole-frame-duration.awk" >"$scratch/duration"
        SOOKI_REPLAY_FPS=$fps "$scratch/replay" <"$scratch/duration" | check_timing >"$scratch/long"
        # evaluated_us measures elapsed score history in both cases. For
        # fixed-rate input the ordinary pair fraction measures original
        # coverage. Each projection excludes both adjacent handoffs.
        awk -F, -v fps="$fps" 'NR>1 && ($3!=fps*301 || $33<300000000 ||
            $5!=(NR==2 ? 0 : int((fps*301+20)/40))) {exit 1}
            NR>1 && ($18!=1000000 || $25!=1000000) {exit 1}
            NR>1 && ($19<299800000 || $19>300100000) {exit 1}
            NR==3 {
                original_us=$19*$12/$3
                if (original_us<284500000 || original_us>285500000) exit 1
            }
            END {if (NR!=3) exit 1}' "$scratch/long"
        # Ordinary VRR must not chase constant GPU/compositor latency or
        # silently start the FSR clock when the Vulkan worker is enabled.
        # M6 starts with a startup reserve and drains it during early warmup.
        SOOKI_REPLAY_FPS=$fps SOOKI_REPLAY_BASELINE=ordinary "$scratch/replay" <"$scratch/duration" |
            awk -F, 'NR>1 && $5 {exit 1}
                NR==2 && ($4>10 || $32>10 || $18<999500 || $33<280000000) {exit 1}
                NR==3 && (!$4 || !$32) {exit 1} END {if (NR!=3) exit 1}'
    done
    # A replacement as costly as the original occasionally takes another
    # 500 us. The wakeup itself also consumes time. Keep all 600 repairs.
    awk 'BEGIN {
        for (i=1; i<=12000; ++i) {
            ticks=int(i*90000/116+0.5)
            first=1000000+int(ticks*100/9)
            ready=first+1400+(i%20==16 ? 13000 : 0)
            cost=(i>100 && i%100==16 ? 6500 : 6000)
            print "thin",i,ticks,first,ready,0,6000,cost,5000,300,8333,116
        }
    }' >"$scratch/thin"
    SOOKI_REPLAY_SMOOTH=1 "$scratch/replay" <"$scratch/thin" | check_timing |
        awk -F, 'NR==2 && ($3!=11999 || $5!=600) {exit 1} END {if (NR!=2) exit 1}'
    SOOKI_REPLAY_SMOOTH=1 SOOKI_REPLAY_BASELINE=schedule-only "$scratch/replay" <"$scratch/thin" |
        awk -F, 'NR==2 && (!$4 || $5 || !$31) {exit 1} END {if (NR!=2) exit 1}'
    # Catch alternating deadline errors on steady input at multiple source
    # rates. Keep timed swaps and post-swap recovery in the same test.
    awk 'BEGIN {
        split("60 75 90 116",rates)
        for (rate=1; rate<=4; ++rate) for (stall=0; stall<=2; ++stall) {
            for (i=0; i<3600; ++i) {
                ticks=int(i*90000/rates[rate]+0.5)
                first=991500+int((ticks*100+4)/9)
                ready=first+1400+(i%20==16 ? (stall==2 ? 13000 : stall*6000) : 0)
                print rates[rate] "-" stall,i,ticks,first,ready,0,3000,2600,(stall ? 0 : 3600),300,8333
            }
        }
    }' | "$scratch/replay" | check_timing >"$scratch/steady"
    awk -F, 'NR>1 && ($3!=3599 || $5!=($1 ~ /-2$/ ? 180 : 0)) {exit 1}
             END {if (NR!=13) exit 1}' "$scratch/steady"
    # A fast projection submitted at draw completion can land a refresh
    # early on a compositor that starts its clock at queue submission.
    # Exercise 45 known gaps and every return from a projection at 100 FPS.
    awk 'BEGIN {
        for (i=1; i<=900; ++i) {
            first=1000000+i*10000
            print "submit",i,i*900,first,first+1400+(i%20==16 ? 12000 : 0),0,6000,3500,5000,0,8333,100
        }
    }' | SOOKI_REPLAY_DISPLAY=submit "$scratch/replay" | check_timing >"$scratch/submit"
    awk -F, 'NR==2 && ($3!=899 || $14!=45 || $16!=45) {exit 1}' "$scratch/submit"
    # The same CPU work and packet jitter must be charged to both paths.
    # Only the earlier draw can finish while input is being serviced.
    awk 'BEGIN {
        for (i=1; i<=900; ++i) {
            ticks=int(i*90000/116+0.5)
            first=1000000+int(ticks*100/9)
            print "poll",i,ticks,first,first+1400+(i%100==50 ? 4000 : 0),0,6000,3500,5000,0,8333,116
        }
    }' >"$scratch/poll"
    SOOKI_REPLAY_POLL=overlap "$scratch/replay" <"$scratch/poll" |
        awk -F, 'NR==2 && ($3!=899 || !$4 || $5 || $24) {exit 1} END {if (NR!=2) exit 1}'
    SOOKI_REPLAY_POLL=draw "$scratch/replay" <"$scratch/poll" | check_timing 1 >"$scratch/draw"
    awk -F, 'NR==2 && ($3!=899 || $5) {exit 1}' "$scratch/draw"
    # Score each flip against motion and also against the known test clock.
    # Check the number of inserted frames, including the first recovery.
    awk -f "$repo/scripts/whole-frame-hitches.awk" | "$scratch/replay" | check_timing >"$scratch/game"
    awk -F, 'NR==1 {next}
        /^game-/ {
            split($1,a,"-"); us=1000000/a[2]; kind=a[3]+0
            inserted=(kind<3 || kind==7 ? 0 : (kind==6 ? 6 : kind-2)*12)
            replaced=(kind==2 || kind==7 || (kind==0 && a[2]==116) ? 30 : 0)
            if ($3!=1199+inserted || $5!=inserted+replaced ||
                $26<us-500 || $27>us+500) exit 1
            next
        }
        $3!=3599 || $5 {exit 1}
        END {if (NR!=37) exit 1}' "$scratch/game"
    # Cross a full 300 s window with packet stalls and late feedback. The
    # target column is deliberately unusable. VRR must supply its own plan.
    awk 'BEGIN {
        for (i=1; i<=38000; ++i) {
            ticks=int(i*90000/116+0.5)
            first=1000000+int(ticks*100/9)
            ready=first+1400+(i%20==16 ? (i%40==16 ? 6000 : 14000) : 0)
            lag=(i%37==0 ? 9900 : 4000)
            print "stress",i,ticks,first,ready,0,3000,2600,lag,300,8333
        }
    }' | SOOKI_FRAME_TIMING=1 "$scratch/replay" >"$scratch/model" 2>"$scratch/trace"
    "$scratch/replay" --verify <"$scratch/trace" >"$scratch/verified"
    # All flips, both sides of each replacement and the last rolling HUD
    # denominator must reconcile. No missing intervals or empty scores.
    awk -F, 'NR==2 {
        if ($5<1 || $3!=$12+$14+$16 || $4!=$13+$15+$17 ||
            $18<=0 || $18>=1000000 || $19<=0 || $19>300100000) exit 1
        print $18,$19,$20
    }' "$scratch/model" >"$scratch/expected"
    awk -F, 'END { if (NR<24 || $1!="model") exit 1; print $3,$4,$5 }' \
        "$scratch/verified" >"$scratch/actual"
    diff -u "$scratch/expected" "$scratch/actual"
    # A feedback timeout inside the one-pending gate resets policy history,
    # not the prepared frame. Replay a fresh first frame with that ordering.
    awk '
        $1=="[pace-v1]" {
            last=$2
            if (!saved && $2>0) {
                if ($3=="release") tail[++n]="reset"
                copy=$0; sub(/^\[pace-v1\] [0-9]+ /, "", copy)
                tail[++n]=copy
                if ($3=="commit") saved=1
            }
        }
        {print}
        END {
            print "[pace-v1]",++last,"reset"
            for (i=1;i<=n;i++) print "[pace-v1]",++last,tail[i]
        }' "$scratch/trace" >"$scratch/gate-reset"
    "$scratch/replay" --verify <"$scratch/gate-reset" >"$scratch/restarted"
    diff -u "$scratch/verified" "$scratch/restarted"
    for fault in missing score duration deadline release aggregate; do
        awk -v fault="$fault" '
            $1!="[pace-v1]" {print; next}
            fault=="aggregate" {next}
            fault=="missing" && $3=="gpu" && !changed++ {next}
            fault=="deadline" && $3=="plan" && !changed++ {$NF+=1}
            fault=="release" && $3=="release" && !changed++ {$NF+=1}
            fault=="score" && $3=="score" && !changed++ {$5+=1}
            fault=="duration" && $3=="score" && !changed++ {$6+=1}
            {print}
        ' "$scratch/trace" >"$scratch/bad"
        if "$scratch/replay" --verify <"$scratch/bad" >/dev/null 2>"$scratch/error"; then
            echo "unexpectedly accepted $fault trace" >&2
            exit 1
        fi
        grep -Eq 'missing or invalid|recorded|no complete scored' "$scratch/error"
    done
    echo "Passed rolling HUD replay, replacement accounting and six invalid trace checks."
else
    "$scratch/replay" "$@"
fi

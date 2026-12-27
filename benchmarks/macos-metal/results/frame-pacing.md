# Even frame times on the zero-copy Metal path

The first Metal prototype used far less CPU than the current macOS player and finished each frame sooner, but at 120 fps the gaps between frames were less even. This follow-up finds out why and tests a fix.

**Result:** with the fix, Metal had more even frame gaps than the current player in every paired 120 fps run. It reached the display 0.5 ms sooner at 1440p120 and at about the same time at 4K120. CPU power stayed 84% lower at 1440p120 and 96% lower at 4K120.

This is a benchmark result on one Mac with prepared clips. It has not been tested on a live stream. The work was done with AI agents.

## Results on the display

Medians of five fresh 8-second runs per version, in random order. The settings were fixed before these runs.

| Mode | Version | Gap spread (SD, ms) | p99 gap (ms) | Due to on-screen (ms) | CPU power (W, est.) |
|---|---|---|---|---|---|
| 4K120 | Current player | 1.05 | 10.77 | 8.14 | 1.75 |
| 4K120 | Metal, no fix | 1.23 | 11.33 | 7.41 | 0.08 |
| 4K120 | **Metal, fixed** | **0.58** | **10.37** | **8.00** | **0.08** |
| 1440p120 | Current player | 0.71 | 10.43 | 6.39 | 0.49 |
| 1440p120 | Metal, no fix | 0.90 | 10.74 | 6.12 | 0.06 |
| 1440p120 | **Metal, fixed** | **0.48** | **9.83** | **5.84** | **0.08** |

An even 120 fps gap is 8.33 ms. Times come from Metal's drawable `presentedTime`.

Fixed Metal against the current player, run by run:

- Gap spread and p99 gap were lower in 5 of 5 pairs in both modes.
- Delay was lower in 5 of 5 pairs at 1440p120 (0.5 to 1.1 ms) and in 4 of 5 at 4K120 (from 0.7 ms sooner to 0.5 ms later).

Gaps between `present` returns, same runs:

| Mode | Version | Spread (SD, ms) | p99 (ms) | Returned over one period late |
|---|---|---|---|---|
| 4K120 | Current player | 0.96 | 10.44 | 3.23% |
| 4K120 | Metal, fixed | 0.41 | 9.90 | 0.21% |
| 1440p120 | Current player | 0.62 | 9.75 | 0.21% |
| 1440p120 | Metal, fixed | 0.35 | 9.09 | 0% |

At 60 fps (three 10-second runs, with longer holds of 8.6 ms at 4K and 7.3 ms at 1440p), the on-screen spread fell from 1.52 to 0.33 ms at 4K60 and from 1.22 to 0.27 ms at 1440p60. Delay was 0.1 to 0.2 ms lower.

## The fix

1. **Wake on time.** The video thread gets a real-time (time constraint) policy and a precise wait: `mach_wait_until`, then a spin of at most 0.3 ms.
2. **Hold the picture for a fixed slot.** Decode starts as soon as the frame is due. The finished picture then waits until a fixed offset before it is drawn and presented: 5.3 ms at 4K120 and 3.6 ms at 1440p120. A frame that misses its slot is shown at once.

Changing QoS to user-interactive, or using the precise wait without the real-time policy, made no useful difference in a short windowless test.

The same fix also evens out the current player, but less so. With a 7.0 ms hold at 4K120, 3.8% of its frames were still late, because the copies often run past the slot. Zero-copy leaves room for the hold.

## Why the gaps were uneven

If `L` is how late a frame's `present` returns, then `gap = period + L(this frame) - L(previous frame)`. Finishing every frame sooner cancels out. Only changes from one frame to the next matter.

Share of the gap variance by source (ms²):

| Source | 4K120 current | 4K120 Metal | 1440p120 current | 1440p120 Metal |
|---|---|---|---|---|
| Decoder submission | 0.79 | 1.18 | 0.29 | 0.39 |
| Wake-up lateness | 0.09 | 0.23 | 0.08 | 0.23 |
| Everything else | 0.04 | 0.05 | 0.04 | 0.01 |
| Total | 0.91 | 1.46 | 0.41 | 0.64 |

- **Decode time depends on the picture.** Most of its frame-to-frame variation repeats at the same place in the clip in every run, for both players (correlation 0.97 to 0.98). On the Metal path that pattern is 7 to 9% larger. The hold hides it.
- **Late wake-ups add the rest.** The real-time policy removes almost all of this term.
- **The Metal import and draw code is not the source.** A control with no Metal import showed most of the same increase.
- **Efficiency cores are not the explanation either.** Extra CPU work moved about 75% of the Metal player's instructions to performance cores, and the gap spread did not change consistently.

Why the decode pattern is slightly larger on the Metal path is not known.

## Optional: lower delay for more power

Keeping the CPU busy for 2.5 ms per frame speeds up decode and display. With shorter holds (5.0 and 2.9 ms), Metal reached the display 1.5 ms sooner than the current player at 4K120 and 2.0 ms sooner at 1440p120, with a spread of 0.39 and 0.46 ms. It used 0.55 W and 0.36 W, so much of the saving is lost at 1440p120. This was a deliberate busy loop to test the effect, not a proposed implementation.

## The 90 ms stall

One run in the first benchmark had a single 90 ms gap, with 80 ms of it in the draw stage. It did not return in 10 minutes each (72,000 frames) of Metal, fixed Metal and the no-copy control at 4K120:

| Version | Longest gap between `present` returns | Longest wait for a drawable | Frames never shown |
|---|---|---|---|
| Metal, no fix | 16.2 ms | 1.0 ms | 4 |
| Metal, fixed | 15.4 ms | 0.1 ms | 3 |
| No-copy control | 13.9 ms | 0.2 ms | 11 |

The cause is still unknown. The first benchmark ran with the monitor powered off and these runs had it on, which may matter but was not tested. With one event in 48,000 frames before, these runs make a frequent stall unlikely but do not rule out a rare one.

## What a live version still needs

- **A frame clock.** The benchmark knows exactly when each frame is due. A live client must estimate that from arrival times and absorb network jitter.
- **An adaptive hold.** These offsets were tuned for these clips on this Mac. A live client should set the hold from recent decode times.
- **Live testing** with input delay, network jitter and changing load.

## Method and limits

- Base M3, 16 GB, macOS 27.3, 3440x1440 display at up to 165 Hz, screen on and unlocked. Hardware HEVC, 8-bit SDR, 2560x1440 output area.
- Each run waited for background CPU use below 30%.
- Delay runs from when a frame was due to `presentedTime`. It does not include network, host or panel response time.
- CPU power is the system's estimate for the player and the decoder service. GPU, media engine and whole-system power were not measured.
- Holds were chosen in a separate three-round sweep, then confirmed in the fresh runs above.
- 10-bit, HDR, Intel Macs, iOS and tvOS were not tested.

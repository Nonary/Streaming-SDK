# Why the leaner player has wider return gaps

**High confidence in the accounting, moderate confidence in the timing mechanism, unknown visibility.** At 120 fps the difference repeats in every block. Most of the ordinary increase is upstream of drawing. At 1440p, variable release lateness contributes most. At 4K, time inside the packet send call contributes most. X reproduces much of both effects without importing or drawing the video surface. M has a smaller, reproducible excess over X. The single large M stall changes the all-run 4K variance materially and deserves separate instrumentation.

This is an offline review of 412b77f. The session reported CGSSessionScreenIsLocked=Yes. I ran no display tests. The historical display was reported powered off, although SDL saw a 165 Hz output.

## Proof

### Exact clock identity

In runtime/src/video/bench.rs lines 420–473, let i be the zero-based measured row, w the warmup count, f the target fps, and dᵢ = first + floor((i+w)·10⁹/f) in ns. Set T = floor(10⁹/f), eᵢ = dᵢ − first − iT. The deadline increment is T + Δeᵢ where Δ means current minus previous. The unknown first cancels. For pre-sleep clock tᵢ, the loop requests hᵢ = max(dᵢ−tᵢ,0). Let uᵢ be actual elapsed through the wake sample, zero when no sleep occurs. Then release_late_ns Lᵢ = tᵢ + uᵢ − dᵢ. When already late it starts immediately with Lᵢ = tᵢ−dᵢ. The backlog column is floor(max(Lᵢ,0)/T), with no deadline reset or skipped picture. No additional backlog periods should be added.

The post-present sample Rᵢ = dᵢ + Pᵢ, where P is present_late_ns (Probe::presented, lines 130–136). Let S be the vector of alloc, memcpy, send, receive, download, export, update, import, draw and present wall columns in ns, with absent import zero. Let Oᵢ = Pᵢ−Lᵢ−ΣSᵢ be the net timing outside those columns, including subtraction of any post-return work counted in them. Define Zᵢ = (eᵢ,Lᵢ,Sᵢ,Oᵢ). Exactly,

    gᵢ = Rᵢ − Rᵢ₋₁ = T + Δeᵢ + ΔPᵢ = T + Σₐ ΔZᵢₐ.

Across 90 runs, 144,000 row identities and backlog checks (18 rows with positive backlog), 143,910 within-run gaps, maximum absolute error **0 ns**. No timestamp for the last warmup return exists in the rows. This verifies arithmetic against recorded lateness. O is a balancing term, so this cannot independently validate the underlying clocks. Substituting frame_wall for P−L misses by up to 6,278,458 ns. The frame timer starts after release and ends after decode_unit returns.

### Exact variance and allocation

Use the same index set of gaps for all quantities within a run. Aₐ is the vector of current Z values for component a, Bₐ the corresponding previous values. C(x,y) = mean(xy)−mean(x)mean(y), with divisor n equal to the gap count. Dₐ = Aₐ−Bₐ. Bilinearity gives

    Hₐᵦ = C(Dₐ,Dᵦ)
         = C(Aₐ,Aᵦ) + C(Bₐ,Bᵦ) − C(Aₐ,Bᵦ) − C(Bₐ,Aᵦ)
    Var(g) = Σₐ Hₐₐ + 2 Σₐ<ᵦ Hₐᵦ = Σₐ Kₐ
    Kₐ = Σᵦ Hₐᵦ = C(Dₐ,g)
    Var(g_M) − Var(g_U) = Σₐ (Kₐ,M − Kₐ,U), U ∈ {F,X}.

Each diagonal includes both endpoint variances minus twice that component's lag-one covariance. Off-diagonals include both directions of cross-lag covariance. Splitting each doubled cross term equally gives the stated K, a transparent accounting convention. Negative contributions are allowed. No stationarity assumption or dropped endpoints. Every run passed both sums with **zero residual in integer arithmetic**, scaling covariances by n²·10¹² for ms². Exact pair terms including every cross-lag are in [matrix.csv](matrix.csv), one upper triangle per run. Its pair_total already doubles off-diagonals. [runs.csv](runs.csv) gives all K values. [paired.csv](paired.csv) gives every component difference, paired minimum, maximum and standard error across blocks.

### Evaluation

Entries are equal-weight means of within-run quantities, rounded independently. Five blocks at 120 fps and ten at 60. A star marks a sensitivity analysis dropping only gaps ending at indices 2008–2040 in block 5 across all three 4K120 variants, covering stall, catch-up and a margin. Unstarred rows retain every gap. No synthetic gap across the cut.

In ms², level_now + level_prev + lag_effect = within + cross = total. These are respectively the two endpoint variances of ΣZ, minus twice their covariance, and the diagonal and doubled off-diagonal sums above. The next table shows selected K terms. The third table uses ms except late_pct and uses right endpoints for work (frame_wall), lateness P and P>T. The last two p99 columns subtract Δ(import+draw+present) or ΔL from each gap before taking nearest-rank p99. These are accounting sensitivities with everything else fixed. The final table gives paired differences in ms² with SE = sample SD of block differences divided by √blocks. Render combines import, draw and present. Rest includes all other terms except release and send.
| mode | path | level_now | level_prev | lag_effect | within | cross | total |
|---|---|---|---|---|---|---|---|
| 1440p120 | F | 0.21212 | 0.21194 | -0.01659 | 0.31157 | 0.09590 | 0.40747 |
| 1440p120 | M | 0.42879 | 0.42809 | -0.18229 | 0.57014 | 0.10445 | 0.67459 |
| 1440p120 | X | 0.38911 | 0.38904 | -0.16340 | 0.54506 | 0.06969 | 0.61475 |
| 1440p60 | F | 1.12344 | 1.11792 | -0.57205 | 1.17439 | 0.49491 | 1.66931 |
| 1440p60 | M | 0.69970 | 0.69761 | -0.14690 | 1.24241 | 0.00801 | 1.25042 |
| 1440p60 | X | 0.75856 | 0.75402 | -0.27365 | 1.21860 | 0.02033 | 1.23893 |
| 4k120 | F | 0.55171 | 0.55029 | 0.03036 | 0.99790 | 0.13446 | 1.13236 |
| 4k120 | M | 5.29425 | 5.28985 | -8.30874 | 3.05293 | -0.77757 | 2.27536 |
| 4k120 | X | 0.71590 | 0.71365 | 0.06908 | 1.26304 | 0.23559 | 1.49863 |
| 4k60 | F | 0.83076 | 0.81967 | 0.51103 | 1.53119 | 0.63028 | 2.16147 |
| 4k60 | M | 1.19257 | 1.17997 | 0.05022 | 2.33217 | 0.09058 | 2.42276 |
| 4k60 | X | 1.22950 | 1.21729 | -0.06595 | 2.27128 | 0.10956 | 2.38084 |
| 4k120* | F | 0.55062 | 0.54920 | 0.02732 | 0.99505 | 0.13210 | 1.12715 |
| 4k120* | M | 0.82779 | 0.82336 | 0.04020 | 1.35239 | 0.33896 | 1.69135 |
| 4k120* | X | 0.71485 | 0.71258 | 0.06538 | 1.25973 | 0.23308 | 1.49281 |

| mode | path | release | send | receive | import | draw | present |
|---|---|---|---|---|---|---|---|
| 1440p120 | F | 0.06454 | 0.30182 | 0.00003 | 0.00000 | 0.00010 | 0.00091 |
| 1440p120 | M | 0.24857 | 0.41060 | 0.00044 | 0.00444 | 0.00463 | 0.00180 |
| 1440p120 | X | 0.22172 | 0.38214 | 0.00043 | 0.00000 | 0.00032 | 0.00750 |
| 1440p60 | F | 0.74210 | 0.59952 | 0.00050 | 0.00000 | 0.00011 | 0.00165 |
| 1440p60 | M | 0.80335 | 0.43434 | 0.00028 | 0.00424 | 0.00402 | 0.00161 |
| 1440p60 | X | 0.77167 | 0.45390 | 0.00028 | 0.00000 | 0.00043 | 0.00982 |
| 4k120 | F | 0.16469 | 0.92999 | 0.00009 | 0.00000 | 0.00023 | 0.00180 |
| 4k120 | M | 0.35461 | 1.34933 | 0.04197 | 0.00884 | 0.54452 | 0.00439 |
| 4k120 | X | 0.27881 | 1.19855 | -0.00011 | 0.00000 | 0.00040 | 0.00766 |
| 4k60 | F | 0.46557 | 1.55134 | 0.00007 | 0.00000 | 0.00002 | 0.00071 |
| 4k60 | M | 0.84896 | 1.54482 | 0.00125 | 0.00557 | 0.00519 | 0.00188 |
| 4k60 | X | 0.78610 | 1.57118 | 0.00040 | 0.00000 | 0.00055 | 0.01113 |
| 4k120* | F | 0.16338 | 0.92624 | 0.00009 | 0.00000 | 0.00023 | 0.00180 |
| 4k120* | M | 0.31111 | 1.34083 | 0.00041 | 0.00897 | 0.01220 | 0.00450 |
| 4k120* | X | 0.27768 | 1.19393 | -0.00011 | 0.00000 | 0.00040 | 0.00762 |

| mode | path | mean_work | mean_late | late_pct | p99 | no_render_p99 | no_release_p99 |
|---|---|---|---|---|---|---|---|
| 1440p120 | F | 4.43915 | 5.21468 | 0.28345 | 9.78237 | 9.76225 | 9.57472 |
| 1440p120 | M | 3.32206 | 4.20855 | 0.05002 | 10.39276 | 10.38004 | 9.76194 |
| 1440p120 | X | 3.34854 | 4.23395 | 0.09170 | 10.29416 | 10.25494 | 9.73786 |
| 1440p60 | F | 7.04251 | 8.63190 | 0.00000 | 19.60970 | 19.59852 | 18.82720 |
| 1440p60 | M | 3.76741 | 5.34141 | 0.00000 | 19.29672 | 19.25363 | 18.26489 |
| 1440p60 | X | 3.83294 | 5.41666 | 0.00000 | 19.24441 | 19.22631 | 18.24891 |
| 4k120 | F | 6.88947 | 7.21286 | 3.31805 | 10.42942 | 10.42870 | 10.35353 |
| 4k120 | M | 4.77681 | 5.50371 | 0.62526 | 11.19231 | 11.12198 | 10.74386 |
| 4k120 | X | 4.87554 | 5.51671 | 0.52522 | 10.88929 | 10.84879 | 10.56456 |
| 4k60 | F | 8.58054 | 10.15876 | 0.00000 | 20.02952 | 20.01867 | 19.63125 |
| 4k60 | M | 5.32905 | 6.89553 | 0.00000 | 20.29687 | 20.25980 | 19.71253 |
| 4k60 | X | 5.29214 | 6.89755 | 0.00000 | 20.30645 | 20.29070 | 19.77710 |
| 4k120* | F | 6.88994 | 7.21321 | 3.31901 | 10.42814 | 10.42658 | 10.34841 |
| 4k120* | M | 4.77027 | 5.42661 | 0.45957 | 11.18047 | 11.10788 | 10.73833 |
| 4k120* | X | 4.87539 | 5.51642 | 0.51793 | 10.88875 | 10.84840 | 10.56428 |

| mode | pair | ΔVar | minimum | maximum | SE | release | send | render | rest |
|---|---|---|---|---|---|---|---|---|---|
| 1440p120 | M-F | 0.26712 | 0.26244 | 0.27859 | 0.00309 | 0.18404 | 0.10877 | 0.00986 | -0.03554 |
| 1440p120 | M-X | 0.05984 | 0.03470 | 0.08505 | 0.00999 | 0.02685 | 0.02846 | 0.00305 | 0.00148 |
| 1440p60 | M-F | -0.41889 | -1.34691 | -0.08039 | 0.14061 | 0.06125 | -0.16518 | 0.00811 | -0.32307 |
| 1440p60 | M-X | 0.01148 | -0.22940 | 0.19260 | 0.03477 | 0.03168 | -0.01955 | -0.00039 | -0.00026 |
| 4k120 | M-F | 1.14300 | 0.47032 | 3.57426 | 0.60805 | 0.18992 | 0.41934 | 0.55571 | -0.02197 |
| 4k120 | M-X | 0.77673 | 0.14450 | 3.19134 | 0.60374 | 0.07580 | 0.15078 | 0.54969 | 0.00047 |
| 4k60 | M-F | 0.26129 | -0.48782 | 0.65853 | 0.10411 | 0.38339 | -0.00652 | 0.01190 | -0.12748 |
| 4k60 | M-X | 0.04192 | -0.29974 | 0.23299 | 0.05831 | 0.06286 | -0.02636 | 0.00095 | 0.00447 |
| 4k120* | M-F | 0.56420 | 0.47032 | 0.68025 | 0.03351 | 0.14773 | 0.41459 | 0.02365 | -0.02177 |
| 4k120* | M-X | 0.19854 | 0.14450 | 0.30038 | 0.02738 | 0.03343 | 0.14690 | 0.01766 | 0.00054 |


### Why faster can be less even

Mean gap telescopes to the average deadline increment plus (P_last−P_first)/n over a contiguous run. Lowering P by any constant cancels in ΔP while reducing or preserving the count above T. For a concrete constant-period 8⅓ ms example, F always returns 8.5 ms after due, M alternates between 4 and 6 ms. F misses every threshold with zero gap variance, M misses none with gaps T ± 2 and variance 4 ms² over balanced pairs. In the actual complete 4K120 data mean work falls from 6.89 to 4.78 ms and late fraction from 3.32% to 0.63% while variance rises. The median of the five whole-run late percentages is 3.375% vs 0.458%, a different summary.

A variance cannot establish p99. Direct paired p99 increases are 0.427–0.761 ms at 1440p120 and 0.642–0.849 ms at 4K120 against F. Against X the ranges are −0.145 to +0.241 and +0.206 to +0.409 ms. Removing the render differences leaves most of the increase. The stall has a much greater impact on variance than on p99.

All five blocks agree in sign for each 120 fps variance comparison. With only five independent fair signs, a two-sided all-same-sign result has probability 2/32 = 0.0625. The direction is reproducible here, with limited independent replication and no population guarantee. At 1440p60 M variance is lower in all ten blocks, with variable magnitude. At 4K60 M−F changes sign and M−X at both 60 fps settings is inconsistent. Treat the paired SEs as descriptive given one machine and shared workloads.

## Physical explanation and attempts to disprove it

**Release.** The harness sleeps once before decode, then submits immediately when ready. If F occupies more of the period, it has less time left to sleep. A falsifiable model is that wake delay is often proportional to available sleep, with deviations when the wake happens earlier or later. For approximate slack h = deadline increment − previous predicted release lateness − previous observed frame_wall, replay L̂ = max(−h, αh), initialized at the first actual L. This approximates unlogged loop overhead as zero, preserves backlog, and holds measured P−L fixed. Estimate α once per mode as median L/(T−previous P) for slack above 1 ms in F block 1. Evaluate on blocks 2–5. At 1440p120 and 4K120 the fitted slopes are 0.2530 and 0.2534. This is empirical, with no claim about an OS timer contract.

Mean predicted / actual run SD in ms on held-out blocks:

|mode|F|M|X|
|---|---|---|---|
|1440p120|0.633 / 0.637|0.712 / 0.821|0.688 / 0.783|
|4K120*|1.061 / 1.060|1.323 / 1.308|1.239 / 1.228|

The fixed fraction captures much of the feedback but misses extra 1440p wake variability. Among slack values above 1 ms, median run fractions with L/slack between 0.225 and 0.275 are 97.6%, 73.2%, 73.4% respectively at 1440p120. A narrow 3–3.5 ms slack bin gives 0.874, 0.887, 0.889 ms p95 release lateness. So slack matters, but identical proportional oversleep alone is insufficient. Simply zeroing ΔL leaves work SDs of 0.561 vs 0.617 ms at 1440p and 0.960 vs 1.113 at 4K (median runs, event isolated). Even perfect releases under frozen work would leave a difference.

**Decode and workload.** In modules/client/decoder.c:441 the send timer spans avcodec_send_packet. Its wall time includes everything that call waits for. In ordinary 4K120, median run mean send is 2.91 / 4.45 / 4.62 ms for F/M/X. Median mean send thread CPU is 0.220 / 0.588 / 0.627 ms. Much occurs off the calling CPU. The median player cycles per CPU ns from usage counters are 3.54 / 1.33 / 1.22, with pcycles/cycles near 100% / 3.7% / 1.3%. The additional copy workload correlates with a different CPU execution regime. These process-wide counters cannot establish the decoder clock, scheduling decisions, or the direction of causality.

A pure random scheduling explanation predicts little repeat covariance at aligned clip positions. With four passes of 600 frames, average the covariances of Δsend against itself at offsets 600, 1200, 1800 within each run. Median 4K120 repeat covariances are 0.839 / 1.037 / 0.993 ms² versus Δsend variances 0.862 / 1.184 / 1.064. A large repeatable component survives, stronger in the lean variants. A pure clip-only model also fails, leaving about 0.020 / 0.139 / 0.069 ms² nonrepeating by this estimator. Clip phase can include deterministic periodic system effects. X and M share much of the change, yet M−X send contributions remain positive across 120 fps blocks. A different buffer lifetime, execution regime or upstream feedback remains possible. The accounting cannot exclude an indirect effect of direct rendering.

## The exceptional gap

Block 5 M 4K120 zero-based row 2008 has an 89.815541 ms gap. Draw took 80.329625 ms wall and 0.189083 ms thread CPU, consistent with blocking or descheduling. Import took 0.090750 ms, present 0.033916 ms. Peak owners were two against a cap of four, with zero cap timeouts. The 50 ms permit wait is inside import. There is no evidence of permit starvation here.

The 6.266375 ms accumulated receive timer cannot simply be added before present. P−L is 85.422833 ms and O is −6.253417 ms. Frame end minus return, adjusted for the small release-to-frame-start offset, is 6.278458 ms. The loop in runtime/src/video.rs:1781–1897 offers the picture and then polls again for empty. The receive counter accumulates calls (decoder.c:44–55,558). The bulk is consistent with the trailing poll after return. Row 2009 starts 84.325042 ms late with backlog ten. P first drops below a period again at 2028.

The loaded SDL2 is sdl2-compat 2.32.70 over SDL 3.4.12, identified from linked images, dylib versions, strings and headers. I checked matching upstream tags, without assuming byte-identical builds. Cocoa uses default renderer selection (video.rs:1263). Under default batching [compat.c](compat.c#L5961), [encoder mapping](syms.h), [SDL flush](SDL_render.c#L5751), and [Metal clear](SDL_render_metal.m#L1773) put a potential [nextDrawable](SDL_render_metal.m#L459) wait in M's draw via metal_direct.m:239. F/X normally flush on [present](SDL_render.c#L5517). [Metal present](SDL_render_metal.m#L2005) schedules the drawable and commits. Thus the same drawable stall can land under different timers. An M-specific wait during surface use or encoding is still possible. A single instance cannot locate the blocked call or estimate a comparative failure rate.

## Decision and discriminating tests

Keep zero-copy. Avoid adding busy work or introducing a presentation delay based on return jitter. At fixed 165 Hz a refresh lasts 1000/165 ≈ 6.06 ms. Even perfect 120 fps spans 11 refreshes per eight frames, with five single and three double holds under ideal synchronized sampling. Phase, compositor policy and buffering determine whether small return shifts cross a boundary. Earlier completion may help. No viewer cadence was measured. An unbuffered 90 ms interruption could cause a conspicuous freeze and catch-up.

1. On an awake output, interleave F/M/X with original sleep versus an absolute-deadline wait in the harness. Log requested sleep, wake, send and both receive calls. Predict a narrower ΔL and a larger reduction at 1440p, with residual send differences at 4K. Rotate the clip start to test whether the repeat pattern follows content. Record CPU residency and cycles. A timing intervention that also changes CPU regime cannot isolate clock effects.
2. In the same runs timestamp encoder acquisition, nextDrawable, direct binding/draw and commit, and collect drawable presented times and frame IDs for all variants. Compare actual holds, missed frames and latency at matched refresh. Retain a rolling trace on long gaps. A repeat stall localized after acquisition in M would strengthen the direct-path case. A wait inside nextDrawable shared with F/X would favor common backpressure. Rare-event attribution may require longer observation.

## Reproduction

Run from this folder with Python 3 and the original relative data tree. [proof.py](proof.py) writes the three CSVs and prints the model results. [tables.py](tables.py) renders the tables from those CSVs. [analyze.py](analyze.py) prints whole-run medians and diagnostics. [more.py](more.py) adds clip-repeat and timer-ratio diagnostics. [check.py](check.py) prints the exceptional rows. The exploratory diagnostics exclude the event window in M only, while the starred proof tables and fitted model use the same index mask in all three variants. No data files were modified.

    python3 proof.py > numbers
    python3 tables.py
    python3 analyze.py > results
    python3 more.py > repeats
    python3 check.py

Source snapshots used for review came from libsdl-org/SDL release-3.4.12 (src/render/SDL_render.c and src/render/metal/SDL_render_metal.m) and libsdl-org/sdl2-compat release-2.32.70 (src/sdl2_compat.c and src/sdl3_syms.h).

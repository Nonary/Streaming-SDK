# Why the zero-copy path (M) has less even gaps than the current player (F)

Reviewer: fable. Data: the 90 paced runs under `ft/results-metal/full` (144,000 frames). Code: `metal-direct` at 412b77f.
Every number below comes from `proof.py` in this folder (`python3 -B proof.py > proof.out`, stdlib only); `proof.out` is its output.

## Answer

- **It is real.** Var(gap) for M minus F is +0.267 ± 0.003 ms² at 1440p120 and +0.535 ± 0.022 ms² at 4K120 (mean of per-block differences ± standard error). Run-to-run spread of the gap SD is about 0.01 ms against a difference of 0.18 to 0.23 ms.
- **It is not the Metal code.** The control X, which has no Metal import code, shows 78% (1440p120) and 68% (4K120) of the same excess. Import, draw and present together contribute *less* variance in M than the copies do in F (−0.02 ms²).
- **Which terms carry it (proved):** decode wait (`send`) and wake-up lateness after the pacing sleep (`release`), plus the covariance between the two.
- **Physical cause (strongly supported, not proved by intervention):** F's copy work keeps the player and the VideoToolbox decoder service on the performance cores. M and X are light enough that both run on the efficiency cores at about 1.2 to 1.3 GHz. There the CPU part of every decode takes about 3 times longer, which stretches the content-driven differences between frames by about 8% and adds a slow wander, and wake-ups from sleep are 8 to 13 times noisier.
- **Viewer effect:** probably none on this display. M also returns each frame 1.8 ms earlier at 4K120 and misses the period 7 times less often.
- **Recommendation:** keep M and do not change the Metal path for this. Details at the end.

The timed experiment was **not run**: when checked (27 Dec, 09:52) both displays reported "Display Asleep: Yes" and the session screen was locked. The brief says not to work around that. The run lock was never taken.

## What was recomputed

The brief's table reproduces (means over runs, ms; M-4K120 without the stall run):

| cell | gap p50 / p95 / p99 / max / SD | mean lateness L | late > 1 period |
|---|---|---|---|
| 1440p120 F | 8.35 / 9.17 / 9.73 / 12.11 / 0.638 | 5.21 | 0.28% |
| 1440p120 M | 8.33 / 9.54 / 10.36 / 12.89 / 0.821 | 4.21 | 0.05% |
| 1440p120 X | 8.33 / 9.47 / 10.26 / 12.77 / 0.784 | 4.23 | 0.09% |
| 4K120 F | 8.31 / 10.04 / 10.43 / 12.37 / 1.064 | 7.21 | 3.36% |
| 4K120 M | 8.29 / 10.46 / 11.17 / 13.82 / 1.293 | 5.45 | 0.49% |
| 4K120 X | 8.32 / 10.23 / 10.88 / 14.01 / 1.224 | 5.52 | 0.57% |
| 4K60 F / M / X | SD 1.468 / 1.556 / 1.542 | 10.16 / 6.90 / 6.90 | 0 |
| 1440p60 F / M / X | SD 1.283 / 1.118 / 1.113 | 8.63 / 5.34 / 5.42 | 0 |

At 1440p60 F is the *less* even one (Var difference M − F = −0.42 ± 0.14 ms²). That cell matters below.

## Proof

### 1. Symbols and the identity

All times are nanoseconds on `CLOCK_UPTIME_RAW`, read in `bench.rs::paced`.

| symbol | meaning | source |
|---|---|---|
| P | period, floor(10⁹ / fps) | `period_ns` |
| d_i | due time of frame i, `first + i·10⁹/fps`; d_i − d_{i−1} = P + ε_i, ε_i ∈ {0, 1} ns | `deadline()` |
| t_i | clock read after the sleep | `t` |
| r_i = t_i − d_i | release lateness | `release_late_ns` |
| b_i, e_i | clock reads before `decode_unit` and in `row()` | `begin`, `end` |
| F_i = e_i − b_i | frame time | `frame_wall` |
| R_i | clock read when present returns (`Probe::presented`) | — |
| L_i = R_i − d_i | present lateness | `present_late_ns` |
| x_{k,i} | timed stages k: alloc, memcpy, send, receive, download, export, update, import, draw, present | `*_wall` |
| o_i = F_i − Σ_k x_{k,i} | untimed code inside the frame | remainder |
| u_i = L_i − r_i − F_i = (b_i − t_i) − (e_i − R_i) | code between the clock reads around the frame | remainder |
| W_i = L_i − r_i | work: release to present return | — |
| h_i ≥ 0 | loop overhead from R_{i−1} to the clock read before the sleep | not recorded |
| w_i ≥ 0 | sleep overshoot (or the cost of skipping the sleep) | not recorded |

By definition of the columns:

    L_i = r_i + Σ_k x_{k,i} + o_i + u_i                                   (1)
    g_i = R_i − R_{i−1} = P + ε_i + L_i − L_{i−1}                         (2)
        = P + ε_i + Δr_i + Σ_k Δx_{k,i} + Δo_i + Δu_i

The pacing code is `t_i = max(d_i, R_{i−1} + h_i) + w_i` (it sleeps only if the due time is still ahead; a late frame goes at once). Substituting into g_i = W_i + t_i − R_{i−1}:

    g_i = W_i + w_i + max(P + ε_i − L_{i−1}, h_i)                         (3)

- No backlog (L_{i−1} + h_i < P): g_i = P + (r_i − r_{i−1}) + (W_i − W_{i−1}), with r_i = w_i.
- Backlog (the previous present returned after this frame was due): r_i = L_{i−1} − P + h_i + w_i and **g_i = W_i + h_i + w_i**. The gap is this frame's work alone.
- In both cases **g_i ≥ W_i**: a gap can never be shorter than the work of its own frame.

Checks on all 144,000 rows:

- (1) holds with residual **0 ns**. This is arithmetic, because o and u are remainders. The real checks are the bounds that the code implies.
- o_i is never negative: minimum 2,292 ns, maximum 258,707 ns.
- u_i lies between −6,278,458 ns and +131,291 ns. The large negative values are eight rows where the *second* `avcodec_receive_frame` call (which runs after present) took 2 to 6 ms; see "The stall". Otherwise |u| is microseconds.
- r_i ≥ 0 on every row (minimum 584 ns). The `backlog` column equals floor(r_i / P) on every row.
- Backlog law: on the 583 rows with L_{i−1} > P, r_i − (L_{i−1} − P) = h_i + w_i is positive on every row: minimum 21,292 ns, median 39,540 ns, 99th percentile 107,090 ns, maximum 6,349,542 ns (the row after one of those eight). **0 violations.**
- Independent clock check: `elapsed_ns` minus Σ_{i≥1}(P + ΔL_i) is the first gap g_0, which is not in the rows. It lies between 5.24 and 17.38 ms in all 90 runs, so nothing is lost between the recorded lateness and the real clock. The ε_i sum to at most N ns per run.

The metric in the brief is g_i = P + ΔL_i, i.e. (2) without ε_i. The largest error is 1 ns.

### 2. Var(g)

From (2), with y_k the components of L (release, each stage, o, u) and sample covariances over the N − 1 pairs:

    Var(g) = Σ_k Σ_l Cov(Δy_k, Δy_l)
    Cov(Δy_k, Δy_l) = C⁺_kl + C⁻_kl − G_kl − G_lk

where C⁺ is the covariance over rows 1..N−1, C⁻ over rows 0..N−2, and G_kl = Cov(y_{k,i}, y_{l,i−1}) is the lag-1 cross-covariance. So

    Var(g) = Σ_k [ V_k + A_k ] + Σ_{k<l} X_kl
    V_k  = C⁺_kk + C⁻_kk            (level, about 2·Var(y_k))
    A_k  = −2·G_kk                  (lag-1 autocovariance; about −2·Var(y_k)·ρ_k)
    X_kl = 2(C⁺_kl + C⁻_kl − G_kl − G_lk)

For a stationary series this is the familiar Var(g) = 2 Σ_k σ_k²(1 − ρ_k) + cross terms: **slow variation (ρ near 1) cancels in a gap, fast variation counts twice.**

Components are grouped: r = release; s = send; q = download + export + update + import + draw + present; z = alloc + memcpy + receive + o + u. Values in ms², mean over runs, own term = V + A:

| term | 1440p120 F | M | X | 4K120 F | M | X |
|---|---|---|---|---|---|---|
| send, own | 0.259 | 0.360 | 0.348 | 0.862 | 1.170 | 1.065 |
| release, own | 0.035 | 0.206 | 0.193 | 0.117 | 0.162 | 0.159 |
| q, own | 0.020 | 0.002 | 0.001 | 0.020 | 0.002 | 0.001 |
| z, own | 0.000 | 0.002 | 0.001 | 0.000 | 0.015 | 0.008 |
| X_rs (release × send) | 0.052 | 0.081 | 0.054 | 0.098 | 0.274 | 0.241 |
| other cross terms | 0.041 | 0.024 | 0.018 | 0.035 | 0.050 | 0.024 |
| **sum** | **0.4075** | **0.6746** | **0.6147** | **1.1324** | **1.6725** | **1.4986** |
| measured Var(g) | 0.4075 | 0.6746 | 0.6147 | 1.1324 | 1.6725 | 1.4986 |

The 14 terms sum to the measured Var(g) in every run of every cell; the largest residual is 4.4 × 10⁻¹⁶ ms². The full table (all 14 terms, all four modes, with run SD) is Section 2 of `proof.out`.

### 3. The difference, term by term

Mean of per-block differences ± standard error, ms². n = 5 blocks (4 at 4K120, where the stall run is excluded), 10 at 60 fps.

**M − F**

| term | 1440p120 | 4K120 | 4K60 | 1440p60 |
|---|---|---|---|---|
| send, own (V_s + A_s) | +0.101 | +0.307 | +0.236 | −0.008 |
| release, own (V_r + A_r) | +0.171 | +0.045 | +0.595 | +0.176 |
| X_rs | +0.029 ± 0.005 | +0.176 ± 0.010 | −0.385 ± 0.037 | −0.121 ± 0.015 |
| q, own | −0.019 | −0.018 | −0.051 | −0.159 |
| all other terms | −0.015 | +0.025 | −0.134 | −0.307 |
| **Var(g_M) − Var(g_F)** | **+0.267 ± 0.003** | **+0.535 ± 0.022** | **+0.261 ± 0.104** | **−0.419 ± 0.141** |

The send term splits exactly into a part locked to the clip and a remainder. Write s_i = m(u_i) + e_i, where m(u) is the mean send time of clip unit u over the runs of that variant. Then Var(Δs) = Var(Δm) + Var(Δe) + 2 Cov(Δm, Δe), and the cross term is below 0.002.

| M − F | Var(Δm), content | Var(Δe), not content |
|---|---|---|
| 1440p120 | +0.049 | +0.052 ± 0.001 |
| 4K120 | +0.200 | +0.108 ± 0.004 |
| 4K60 | +0.175 | +0.061 ± 0.001 |
| 1440p60 | +0.001 | −0.010 ± 0.018 |

(Var(Δm) has no run-level error because m is the pooled profile.)

So at 4K120 the +0.535 is: content-locked decode differences +0.200, non-content decode wander +0.108, release × send covariance +0.176, release itself +0.045, everything else +0.007. At 1440p120 the +0.267 is: release +0.171, decode content +0.049, decode wander +0.052, X_rs +0.029, rest −0.034. The Metal stages are in q, and q is negative.

**M − X**: +0.060 ± 0.010 (1440p120), +0.173 ± 0.013 (4K120), +0.042 ± 0.058 (4K60), +0.012 ± 0.035 (1440p60). At 4K120 it is carried by send (content +0.039, non-content +0.066 ± 0.004), X_rs (+0.033 ± 0.009) and send × q (+0.026 ± 0.005). The own term of import + draw + present differs by +0.001. So M is slightly less even than X at 120 fps, and the excess sits in the decode wait, not in the Metal stages.

### 4. Lower mean, fewer late frames, yet larger variance

- **Mean.** By (2), mean(g) = P + (L_{N−1} − L_0)/(N − 1). Every variant has the same mean gap whatever its speed. Adding a constant to L changes neither g nor Var(g): **the gap sees only increments of L, never its level.**
- **Late frames.** The late share is the fraction of rows with L_i > P. It depends on the level: on how far the mean of L sits below P, measured in SDs of L. At 4K120 F has (P − mean L)/SD L = (8.33 − 7.21)/0.745 = 1.50 and 3.36% late. M has (8.33 − 5.45)/0.900 = 3.21 and 0.49% late. M's lateness is wider but its centre is 1.77 ms further from the limit.
- **Variance.** Var(g) = Var(ΔL). A faster path lowers the level and says nothing about the increments. Here the increments grew, for the reasons in step 5.
- **The floor.** By (3), g_i ≥ W_i. F at 4K120 never works less than 5.18 ms, so its shortest gap is 5.39 ms and only 0.42% of its gaps are shorter than one 165 Hz refresh (6.06 ms). M's work can be as short as 1.93 ms; 3.76% of its gaps are shorter than a refresh. F's slowness clips the short side of its own gap distribution. In the variance identity this shows up as F's small X_rs: after a late frame, r_i rises with L_{i−1}, which cancels part of the swing.

**p99 is not a function of the variance.** p99(g) = P + q₀.₉₉(ΔL). The standardised value (p99 − P)/SD(g) is 1.97 for F, 2.20 for M and 2.08 for X at 4K120, and 2.18 / 2.46 / 2.46 at 1440p120. The shapes differ, so M's p99 is higher than its SD alone would give. For the rows at or above each run's p99, the mean of each component's increment sums exactly to the mean tail excess:

| 4K120, mean of g − P over the top 1% | total | release | send | q | z |
|---|---|---|---|---|---|
| F | 2.889 | +0.130 | +2.601 | +0.142 | +0.016 |
| M | 3.618 | +0.294 | +3.099 | +0.057 | +0.168 |
| X | 3.446 | +0.288 | +3.039 | +0.019 | +0.101 |

The tail is decode: 86 to 90% of it is the send increment. About a third to a half of the tail rows are the same clip units in every run (the frames that follow a cheap frame with an expensive one), and F and M share them. M's tail is +0.73 ms longer: send +0.50, release +0.16, z +0.15, q −0.09.

### 5. Where the proof stops, and the physical model

Steps 1 to 4 prove **which terms** differ. They do not say why decode wait and wake-up lateness behave differently. That needs a physical model. What follows is evidence, in decreasing order of strength.

**Measured directly (not inference).** `proc_pid_rusage` counters in every result file give the share of cycles spent on performance cores:

| cell | player P-core share | player clock | decoder service P-core share | decoder CPU per frame | instructions per frame (decoder) |
|---|---|---|---|---|---|
| F 1440p120 / 4K120 / 4K60 | 1.00 / 1.00 / 1.00 | 1.96 / 3.53 / 2.19 GHz | 1.00 | 0.43 / 0.46 / 0.55 ms | 1.20 / 1.44 / 1.45 M |
| M, all modes | 0.02 to 0.03 | 1.20 to 1.32 GHz | 0.02 to 0.03 | 1.28 to 1.60 ms | same |
| X, all modes | 0.02 to 0.04 | 1.19 to 1.22 GHz | 0.02 to 0.03 | 1.32 to 1.60 ms | same |
| F 1440p60 | 0.15 | 1.99 GHz | 0.09 | 0.94 ms | 1.21 M |

The decoder service executes the same instructions per frame in every variant and takes about 3 times longer in M and X. The code sets no thread QoS anywhere (`grep` finds none), so placement is the system's choice.

**Model.** `send` is `avcodec_send_packet` with one thread, which submits to VideoToolbox and waits. Its wall time is S = H + C, where C is the CPU time on the path (the player's own parse, `send_cpu`, plus the decoder service) and H is everything else (hardware decode, waiting). Moving to the efficiency cores multiplies C and leaves H alone.

Predictions, each of which could have failed:

1. *Mean.* S_M − S_F should equal C_M − C_F in each mode. Eight comparisons (M − F and X − F, four modes): send wall differs by +0.71 to +1.67 ms, CPU by +0.67 to +1.48 ms. Slope through the origin 1.09, root-mean-square miss 0.12 ms. H is then nearly the same for all three variants in a mode (1440p120: 1.17 / 1.22 / 1.22 ms; 4K120: 2.23 / 2.42 / 2.42). **Holds**, with 0.03 to 0.19 ms left over.
2. *Frame by frame.* If the non-content wander e_i is a change of speed common to the player and the decoder service, it should follow the non-content part of `send_cpu` with slope about C / send_cpu ≈ 3.4. In the 9 cells on efficiency cores (including F-1440p60): correlation 0.92 to 0.95, slope 3.11 to 3.64 against a predicted 3.38 to 3.49. **Holds.** On performance cores there is almost no wander to explain (Var(e) 0.006 to 0.009 against 0.17 to 0.23).
3. *Content.* The per-unit profile of M should be F's profile stretched: m_M(u) = a + b·m_F(u). Fit: b = 1.05 to 1.09, correlation 0.973 to 0.994, and b²·Var(Δm_F) predicts Var(Δm_M) as 0.300 (measured 0.303), 0.986 (1.049), 1.452 (1.433). The offset a of 1.1 to 1.5 ms cancels in a gap; only the stretch counts. **Holds**, with 6% unexplained at 4K120.
4. *The natural experiment.* Where F itself is on efficiency cores, its advantage should vanish. At 1440p60 (P-core share 0.15): b = 1.008, Var(Δm) 0.373 against 0.374, Var(Δe) the same within error, and F is the less even variant overall. **Holds.**
5. *Release.* On rows that slept, r_i = a + c·(sleep length) + η_i. The slope c is 0.20 to 0.25 in every 120 fps cell and in F-4K60: the wake-up is late by about 22% of the requested sleep, levelling off near 1.6 ms for sleeps over about 7 ms. That is the same in F and M, and it is a property of `thread::sleep` in the harness. What differs is the scatter Var(η): 0.000 to 0.006 ms² on performance cores at 120 fps against 0.034 to 0.081 on efficiency cores. Because c > 0, a short previous frame means a longer sleep and a later release, which is why release and send covary (X_rs).

**What the model does not explain or prove.**
- No intervention was made. Core placement is measured, and it predicts the send term quantitatively, but "placement causes it" rests on observation across 12 cells plus prediction 4. Load, clock speed and core type move together in this data.
- Why the system puts M on efficiency cores is inference (low load of the process and of the decoder service it calls).
- The source of the slow wander on efficiency cores (clock changes, or the other software that was using 1.0 to 1.8 cores) is not identified.
- M − X at 120 fps (+0.06 and +0.17 ms²) is located in the send term but not explained.
- The per-unit version of prediction 2 fits less well at 4K (slope 1.6 to 2.0 instead of about 3.4).
- H is higher at 60 fps than at 120 fps by 0.2 to 0.35 ms in all variants; not explained, and it cancels between variants.

**Smallest experiment that would settle causation** (about 2 minutes, needs an unlocked, awake display): run F-1440p120 twice normally and twice as `taskpolicy -c utility <player> bench-video …`, which pushes it to the efficiency cores without changing its work. Prediction: P-core share falls below 0.2, mean send rises from 1.77 to about 3.0 ms, and gap SD rises from 0.64 to at least 0.8. If F stays at 0.64 on efficiency cores, the model is wrong. The converse (M on performance cores) needs a one-line QoS change in a copy of the source and a rebuild.

## Competing explanations tested

| explanation | result |
|---|---|
| The Metal import or draw adds jitter | Refuted. X has no such code and shows most of the effect; q's own term is 10 times smaller in M than in F. |
| Run order, heat, or a few bad runs | Refuted. Order was shuffled per block; per-run gap SD spans 0.63 to 0.64 (F) and 0.81 to 0.83 (M) at 1440p120. |
| An artefact of the metric | Partly true. The metric is present-return time, not on-screen time, and the release term exists only because the harness paces with a sleep. Release itself is about two thirds of the 1440p120 excess and under a tenth at 4K120 (a further third there through its covariance with send). The send part is real decode-time behaviour. |
| Longer sleeps alone (timer slop) | Refuted as the main cause. The slope c is the same in F and M; the scatter around it follows the core type. F-4K60 sleeps 6.5 ms on performance cores with Var(r) 0.09; F-1440p60 sleeps 8.0 ms on efficiency cores with Var(r) 0.32. |
| F is smoother because it is slower (floor g ≥ W) | True but secondary. It clips F's short gaps at 4K120 and lowers X_rs; it does not apply at 1440p120, where the difference is as significant. |

## The stall

Block5, M-4K120, row 2008: gap 90 ms. Order of events inside the frame, from the columns and the code:

1. send 4.94 ms, normal.
2. import 0.09 ms, normal. The cap on live surfaces was not involved (`cap_timeouts` 0, peak live 2).
3. **draw 80.33 ms wall, 0.19 ms CPU**: the thread was waiting, not computing. In M the draw stage contains `SDL_RenderGetMetalCommandEncoder`, which flushes SDL's queue and starts the render pass; that is where SDL takes the next drawable from the layer. In F and X the same step runs inside `SDL_RenderPresent`, i.e. in the `present` column. (SDL's source is not in `deps`, only the library, whose strings include `nextDrawable`; that this call is the one that blocked is inference.)
4. present 0.03 ms.
5. The second `avcodec_receive_frame` call, after present: **6.27 ms of pure CPU** (u_i = −6.28 ms). The brief's "receive_wall 6.27 ms" came after the stall, not before it.

Step 5 is not unique to this run. A burst of 1.4 to 6.3 ms of CPU, on the player thread, in the first libav call after present (`receive`) or the first of the next frame (`alloc`), appears about 20.4 to 22.0 s after the first paced frame (three times near 10.6 s instead) in 11 of 20 M runs and 10 of 20 X runs at 1440p120, 4K120 and 4K60, and visibly in 2 F runs. Its cost grows with picture size (1.4 to 2.5 ms at 1440p, 2.2 to 6.3 ms at 4K). Its cause is unknown.

So: the trigger is **not** specific to the Metal path, because X has it equally often. The 80 ms wait happened once, in M's first GPU call of the frame, immediately before that burst. In the five X rows where the burst fell in `receive`, present was normal (0.23 to 0.28 ms); one other X run shows a 1.25 ms wait in present at 21.3 s. Counts: 1 stall in 48,000 M frames, 0 in 48,000 X, 0 in 48,000 F. That cannot separate the rates (0 of 48,000 allows up to about 3 per 48,000 at 95%). **Whether the Metal path makes the wait more likely is open.** M does differ in one relevant way: it holds decoder surfaces as textures until the GPU has finished with them. The displays were off during the runs, which may also matter for drawable turnover.

To settle it: time the encoder acquisition separately from the draw in M, and run M and X for 10 minutes each at 4K120 with the display on, logging any stage over 10 ms.

## Effect on a viewer

- **Not measured.** The gaps are between returns of present, and the display was asleep.
- Model for this display (fixed 165 Hz; a frame appears at the first refresh after present; a frame replaced before a refresh is never shown; 40 random refresh phases per run): at 4K120, frames never shown are 0.03% for F, 0.34% for M and 0.22% for X; at 1440p120, 0.19%, 0.20% and 0.25%. The SD of the on-screen interval is 2.935 to 2.945 ms in every case against 2.934 ms for a perfectly even source. 120 fps on 165 Hz already alternates between one and two refreshes per frame; that cadence (SD 2.93 ms) dwarfs the 0.01 ms that F and M differ by.
- On a variable-refresh display the gaps would be shown as they are: SD 1.29 against 1.06 ms on an 8.33 ms period. That is unlikely to be visible, but it is not tested.
- In real streaming, frames are released by network arrival, not by this sleep, so the release term (most of the 1440p120 excess) does not carry over. The decode term does, if the real player also lands on efficiency cores; that is not known, because the real player also runs network, audio and input threads.
- In M's favour and directly relevant to a viewer: 1.77 ms lower present lateness at 4K120 (1.01 ms at 1440p120), 0.49% instead of 3.36% of frames returning more than a period late, and about half the player CPU (0.31 against 0.59 cores).

## Recommendation

1. **Ship M as designed.** The uneven gaps are not caused by the Metal path and would follow any change that removes the copies. Do not add work or a busy wait to buy evenness.
2. **Do not read gap SD from this harness as a regression signal** without the core share next to it. Add the P-core share (already in the counters) to the report, and replace `thread::sleep` in the pacing loop with a precise wait (absolute-deadline wait plus a short spin), which removes the 22% sleep slop from every variant.
3. **If evenness matters later**, fix it where it arises: ask for performance cores for the decode-and-present thread (a user-interactive QoS is the cheap first test; measure the P-core share and the send time before and after), or present against the display's refresh so on-screen timing no longer depends on when present returns.
4. **Run the two short experiments** when the display is awake: the `taskpolicy` test above (settles the cause) and the 10-minute soak with the encoder acquisition timed separately (settles the stall).

## Evidence status

| claim | status |
|---|---|
| M and X have higher gap variance than F at 120 fps and at 4K60; F is higher at 1440p60 | Established (25 to 86 standard errors at 120 fps; 2.5 at 4K60; 3.0 at 1440p60) |
| The excess sits in send, release and their covariance, not in Metal stages | Proved (exact identity, residual below 10⁻¹⁵ ms²) |
| F runs on performance cores; M and X on efficiency cores; the decoder service follows | Established (counters) |
| Slower decoder CPU work explains the send term | Strongly supported (four predictions hold); not proved by intervention |
| Wake-up scatter is larger on efficiency cores | Supported (cell comparison); not proved by intervention |
| Why M exceeds X slightly | Not explained |
| The stall is specific to the Metal path | Open; the trigger is not |
| A viewer sees a difference | Not measured; model says no on this display |

## Files

- `proof.py`: reproduces every number; reads only the result files.
- `proof.out`: its output (Sections 1 to 7 and 5f).

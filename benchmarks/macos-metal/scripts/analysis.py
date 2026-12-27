"""Pure analysis of bench-video run files. Stdlib only; unit tests in test_analysis.py."""
import random
import statistics

PACED = ("X", "F", "M")
MATCHED_WINDOW_FIELDS = ("output_size", "destination", "display", "window_flags_start", "window_flags_end")

TICK_NUMER, TICK_DENOM = 125, 3          # Mach tick = 41.667 ns on Apple silicon
HOLD = 0.995                             # "holds a rate": 99.5% of target fps
UNIMPORTANT = {"cpu_cores": 0.10, "copy_share": 0.10, "late_pp": 0.1}
IMPORTANT = {"cpu_cores": 0.25, "late_pp": 1.0}
WINDOW_HIDDEN, WINDOW_MINIMIZED, WINDOW_SHOWN, WINDOW_FOCUS = 0x8, 0x40, 0x4, 0x200
MEDIA = ("sdl", "avcodec", "avutil", "swscale", "avformat", "swresample", "avfilter")


def ticks_to_ns(ticks):
    return ticks * TICK_NUMER / TICK_DENOM


def percentile(values, q):
    """Linear interpolation between closest ranks; q in 0..100."""
    if not values:
        raise ValueError("percentile of no values")
    v = sorted(values)
    pos = (len(v) - 1) * q / 100
    lo = int(pos)
    hi = min(lo + 1, len(v) - 1)
    return v[lo] + (v[hi] - v[lo]) * (pos - lo)


def bootstrap_median(values, seed=1, samples=10000):
    """Rough 95% percentile-bootstrap interval of the median."""
    rng = random.Random(seed)
    n = len(values)
    meds = [statistics.median([values[rng.randrange(n)] for _ in range(n)]) for _ in range(samples)]
    return [percentile(meds, 2.5), percentile(meds, 97.5)]


def paired(a, b, seed=1):
    """Paired differences a[i]-b[i], matched by position (same block)."""
    if len(a) != len(b) or not a:
        raise ValueError("paired series must be non-empty and of equal length")
    d = [x - y for x, y in zip(a, b)]
    return {"median": statistics.median(d), "values": d, "range": [min(d), max(d)],
            "interval_rough": bootstrap_median(d, seed) if len(d) > 1 else None, "n": len(d)}


def column(run, name):
    i = run["columns"].index(name)
    return [row[i] for row in run["rows"]]


def service_usage(run):
    """(pid, start, end) of the VideoToolbox service that grew, or (None, reason)."""
    start = {(s["pid"], s["start_abstime"]): s for s in run["usage_start"]["vt_services"]}
    grown = []
    for s in run["usage_end"]["vt_services"]:
        before = start.get((s["pid"], s["start_abstime"]))
        if before is None:
            return None, "a decoder service appeared during the measurement"
        delta = s["instructions"] - before["instructions"]
        if delta > 0:
            grown.append((delta, before, s))
    grown.sort(key=lambda g: g[0], reverse=True)
    if not grown:
        return None, "no decoder service counter grew"
    if len(grown) > 1 and grown[1][0] > 0.05 * grown[0][0]:
        return None, "more than one decoder service was busy"
    return (grown[0][1], grown[0][2]), None


def usage_delta(before, after, seconds):
    ticks = after["user_ticks"] + after["system_ticks"] - before["user_ticks"] - before["system_ticks"]
    cpu = ticks_to_ns(ticks) / 1e9
    return {"cpu_s": cpu, "cpu_cores": cpu / seconds,
            "instructions": after["instructions"] - before["instructions"],
            "cycles": after["cycles"] - before["cycles"],
            "energy_j": (after["energy_nj"] - before["energy_nj"]) / 1e9}


STAGES = ["alloc", "memcpy", "send", "receive", "download", "export", "update", "draw",
          "present", "frame"]


def run_metrics(run):
    frames = run["frames"]
    seconds = (run["usage_end"]["at_ns"] - run["usage_start"]["at_ns"]) / 1e9
    paced = run["variant"] in PACED
    metal = run["variant"] == "M"
    fps = run["mode"][2]
    out = {
        "variant": run["variant"], "frames": frames, "window_s": seconds,
        "player": usage_delta(run["usage_start"]["player"], run["usage_end"]["player"], seconds),
        "achieved_fps": frames / (run["elapsed_ns"] / 1e9),
        "stages_ms": {}, "stage_cpu": run.get("timers", 1) == 1,
    }
    out["player"]["cpu_ms_per_frame"] = out["player"]["cpu_s"] * 1000 / frames
    service, why = service_usage(run)
    if service:
        out["service"] = usage_delta(service[0], service[1], seconds)
        out["service"]["cpu_ms_per_frame"] = out["service"]["cpu_s"] * 1000 / frames
    else:
        out["service"], out["service_note"] = None, why
    stages = STAGES + ["import"] if metal else STAGES
    for stage in stages:
        for kind in ("wall", "cpu"):
            v = column(run, f"{stage}_{kind}")
            out["stages_ms"][f"{stage}_{kind}"] = {
                **{f"p{q}": percentile(v, q) / 1e6 for q in (50, 95, 99)},
                "mean": sum(v) / len(v) / 1e6,
            }
    if not metal:
        copy = [sum(t) for t in zip(column(run, "download_wall"), column(run, "export_wall"),
                                    column(run, "update_wall"))]
        out["copy_stage_p95_ms"] = percentile(copy, 95) / 1e6
    else:
        out["import_p95_ms"] = out["stages_ms"]["import_wall"]["p95"]
        out["direct"] = run["details"]["direct"]
    units = column(run, "unit_bytes")
    size = run["details"]["frame_bytes"]
    v = run["variant"]
    out["bytes_per_frame_calculated"] = {
        "packet_memcpy": sum(units) / len(units),
        "download": size if v in ("T", "Tr", "E", "F") else 0,
        "export": size if v in ("E", "F") else 0,
        "upload": size if v == "F" else 0,
    }
    if paced:
        for kind in ("wall", "cpu"):
            total = [a + b for a, b in zip(column(run, f"draw_{kind}"), column(run, f"present_{kind}"))]
            out["stages_ms"][f"draw_present_{kind}"] = {
                **{f"p{q}": percentile(total, q) / 1e6 for q in (50, 95, 99)},
                "mean": statistics.mean(total) / 1e6,
            }
        period = run["details"]["period_ns"]
        late = column(run, "present_late_ns")
        backlog = column(run, "backlog")
        release = column(run, "release_late_ns")
        out["period_ms"] = period / 1e6
        out["late_fraction"] = sum(x > period for x in late) / len(late)
        out["holds_rate"] = out["achieved_fps"] >= HOLD * fps
        out["backlog"] = {"p95": percentile(backlog, 95), "max": max(backlog)}
        out["release_late_ms"] = {f"p{q}": percentile(release, q) / 1e6 for q in (50, 95, 99)}
    return out


def check_run(run, expect):
    """Validity failures of one run. expect: frameworks dir, display (w, h, hz), headless."""
    bad = []
    n, v, d = run["frames"], run["variant"], run["details"]
    if len(run["rows"]) != n or run["units"] != n or run["decoded"] != n:
        bad.append(f"units {run['units']}, decoded {run['decoded']}, rows {len(run['rows'])}, wanted {n}")
    if d["hardware_frames"] != n:
        bad.append(f"only {d['hardware_frames']} of {n} frames were VideoToolbox frames")
    if run["leases"]["acquired"] != run["leases"]["released"]:
        bad.append("surface leases unbalanced")
    if run["timebase"] != [TICK_NUMER, TICK_DENOM]:
        bad.append(f"unexpected Mach timebase {run['timebase']}")
    if v == "Tr" and d["download_buffer_changes_total"] != 1:
        bad.append("download buffer was not reused")
    for path in run["images"]:
        name = path.rsplit("/", 1)[-1].lower()
        if any(m in name for m in MEDIA) and not path.startswith(("/System/", "/usr/lib/", expect["frameworks"] + "/")):
            bad.append(f"media library loaded from outside the pinned stack: {path}")
    if not any(p.startswith(expect["frameworks"]) and "SDL3" in p for p in run["images"]):
        bad.append("pinned SDL3 was not the SDL3 loaded")
    if v not in PACED:
        return bad
    if run["submitted"] != n:
        bad.append(f"submitted {run['submitted']}, wanted {n}")
    if d["uploads"] != (n if v == "F" else 0):
        bad.append(f"{d['uploads']} texture uploads in {v}")
    for key in ("geometry_changes", "hidden_frames"):
        if d[key] != 0:
            bad.append(f"{key} {d[key]} during the measured frames")
    if v == "M":
        bad.extend(check_direct(run))
    if expect.get("headless") and v != "M":
        return bad
    if d["renderer"] != "metal":
        bad.append(f"renderer is {d['renderer']}, not metal")
    w, h, hz = expect["display"]
    shown = d["display"]
    if (shown["width"], shown["height"], shown["refresh"]) != (w, h, hz):
        bad.append(f"display is {shown['width']}x{shown['height']}@{shown['refresh']}, wanted {w}x{h}@{hz}")
    if d["output_size"] != [w, h]:
        bad.append(f"renderer output is {d['output_size']}, not fullscreen {w}x{h}")
    elif d["destination"] != [(w - 2560) // 2, (h - 1440) // 2, 2560, 1440]:
        bad.append(f"destination {d['destination']} is not centred 2560x1440")
    for key in ("window_flags_start", "window_flags_end"):
        f = d[key]
        if not f & WINDOW_SHOWN or f & (WINDOW_HIDDEN | WINDOW_MINIMIZED):
            bad.append("window was hidden or minimised")
            break
    return bad


def check_direct(run):
    details = run["details"]
    direct = details.get("direct")
    if not isinstance(direct, dict) or not isinstance(direct.get("session"), dict):
        return ["M is missing direct and session counters"]
    session = direct["session"]
    bad = []
    if details.get("metal_direct") != "required":
        bad.append("M did not require Metal direct")
    if run.get("profile") not in ("h264", "hevc", "av1"):
        bad.append("M requires an 8-bit 4:2:0 profile")
    for key in ("imports", "draws"):
        if direct.get(key) != run["decoded"]:
            bad.append(f"{key} {direct.get(key)}, expected {run['decoded']}")
    for key in ("no_pass", "import_failed", "cap_timeouts", "live_after_drain"):
        if direct.get(key) != 0:
            bad.append(f"{key} {direct.get(key)}, expected zero")
    for key in ("no_pass", "import_failed", "cap_timeouts"):
        if session.get(key) != 0:
            bad.append(f"session {key} {session.get(key)}, expected zero")
    peak = direct.get("peak_live")
    if not isinstance(peak, int) or not 1 <= peak <= 4 or peak != session.get("peak_live"):
        bad.append(f"invalid session peak_live {peak}")
    created, destroyed = session.get("owners_created"), session.get("owners_destroyed")
    if not isinstance(created, int) or created < run["decoded"] or created != destroyed:
        bad.append(f"unbalanced session Metal owners ({created} created, {destroyed} destroyed)")
    if direct.get("pixel_format") not in ("420v", "420f"):
        bad.append(f"unexpected direct pixel format {direct.get('pixel_format')}")
    if direct.get("filter") not in ("nearest", "linear"):
        bad.append(f"unexpected direct filter {direct.get('filter')}")
    if (len(run["columns"]) != 26 or run["columns"][-2:] != ["import_wall", "import_cpu"]
            or len(set(run["columns"])) != 26 or any(len(row) != 26 for row in run["rows"])):
        bad.append("M requires 26 columns ending in import_wall and import_cpu")
    else:
        for stage in ("download", "export", "update"):
            for kind in ("wall", "cpu"):
                name = f"{stage}_{kind}"
                if name not in run["columns"] or any(column(run, name)):
                    bad.append(f"{name} must be zero in every M row")
        if not run.get("timers") and any(column(run, "import_wall") + column(run, "import_cpu")):
            bad.append("M recorded import timing with timers off")
    return bad


def window_mismatches(details_by_variant):
    return [f"{variant} {field} differs from X"
            for variant in ("F", "M")
            for field in MATCHED_WINDOW_FIELDS
            if details_by_variant[variant][field] != details_by_variant["X"][field]]


def compare_metal(blocks, mode, seed=1):
    """Paired run metrics for one mode. Raise on incomplete, invalid or duplicate blocks."""
    ids = [f"{variant}-{mode}" for variant in PACED]
    series = {run_id: [] for run_id in ids}
    seen = set()
    for block in blocks:
        runs, order = block["runs"], block.get("order", [])
        if (block.get("status") != "complete" or block["name"] in seen
                or len(order) != len(set(order)) or set(order) != set(runs)
                or any(run_id not in runs or runs[run_id]["variant"] != variant
                       for run_id, variant in zip(ids, PACED))):
            raise ValueError(f"incomplete, invalid or duplicate paired block for {mode}")
        if window_mismatches({variant: runs[run_id]["window"] for run_id, variant in zip(ids, PACED)}):
            raise ValueError(f"unmatched windows in paired block for {mode}")
        seen.add(block["name"])
        for run_id in ids:
            series[run_id].append(runs[run_id])
    metrics = {
        "cpu_cores": lambda r: r["player"]["cpu_cores"],
        "late_points": lambda r: 100 * r["late_fraction"],
        "fps": lambda r: r["achieved_fps"],
        "player_minstructions_per_frame": lambda r: r["player"]["instructions"] / r["frames"] / 1e6,
        "player_energy_mj_per_frame": lambda r: 1000 * r["player"]["energy_j"] / r["frames"],
        "draw_present_wall_p95_ms": lambda r: r["stages_ms"]["draw_present_wall"]["p95"],
        "draw_present_cpu_p95_ms": lambda r: r["stages_ms"]["draw_present_cpu"]["p95"],
    }
    if all(r["service"] for rs in series.values() for r in rs):
        metrics["service_cpu_cores"] = lambda r: r["service"]["cpu_cores"]
    if not all(r["stage_cpu"] for rs in series.values() for r in rs):
        del metrics["draw_present_cpu_p95_ms"]  # those clocks were off: zeros, not measurements
    out = {}
    for label, a, b in (("F-M", "F", "M"), ("M-X", "M", "X")):
        out[label] = {key: paired(list(map(metric, series[f"{a}-{mode}"])),
                                  list(map(metric, series[f"{b}-{mode}"])), seed)
                      for key, metric in metrics.items()}
    out["F-M"]["description"] = "Whole renderer change including import, shader and batching"
    return out


def classify(cpu_cores, copy_p95_ms, period_ms, late_pp, f_misses):
    """The plan's decision rule for one mode (F-X)."""
    if f_misses or late_pp >= IMPORTANT["late_pp"] or cpu_cores >= IMPORTANT["cpu_cores"]:
        return "important"
    if (cpu_cores < UNIMPORTANT["cpu_cores"] and copy_p95_ms < UNIMPORTANT["copy_share"] * period_ms
            and late_pp < UNIMPORTANT["late_pp"]):
        return "unimportant"
    return "modest"


def compare(x_runs, f_runs, fps, seed=1):
    """F-X for one mode from run_metrics dicts paired by position."""
    cpu = paired([f["player"]["cpu_cores"] for f in f_runs], [x["player"]["cpu_cores"] for x in x_runs], seed)
    late = paired([100 * f["late_fraction"] for f in f_runs], [100 * x["late_fraction"] for x in x_runs], seed)
    copies = [f["copy_stage_p95_ms"] for f in f_runs]
    period = 1000 / fps
    f_fps = statistics.median(f["achieved_fps"] for f in f_runs)
    x_fps = statistics.median(x["achieved_fps"] for x in x_runs)
    misses = x_fps >= HOLD * fps and f_fps < HOLD * fps
    copy = statistics.median(copies)
    verdict = classify(cpu["median"], copy, period, late["median"], misses)
    # Ambiguous: moving within the rough intervals would change the verdict.
    copy_interval = bootstrap_median(copies, seed)
    corners = {classify(c, p, period, l, misses)
               for c in (cpu["interval_rough"] or []) + [cpu["median"]]
               for l in (late["interval_rough"] or []) + [late["median"]]
               for p in copy_interval + [copy]}
    svc = [(f["service"], x["service"]) for f, x in zip(f_runs, x_runs)]
    return {
        "estimated_avoidable_cpu_cores": cpu, "late_points": late,
        "copy_stage_p95_ms": {"median": copy, "values": copies, "interval_rough": copy_interval},
        "frame_period_ms": period, "x_fps_median": x_fps, "f_fps_median": f_fps,
        "f_misses_rate_x_holds": misses, "verdict": verdict, "ambiguous": len(corners) > 1,
        "service_cpu_cores": paired([f["cpu_cores"] for f, _ in svc], [x["cpu_cores"] for _, x in svc], seed)
        if all(f and x for f, x in svc) else "unidentified; player CPU only",
    }


def pilot_stops(comparisons):
    """Stop only with two valid 4K comparisons, both unimportant."""
    return len(comparisons) == 2 and all(c["verdict"] == "unimportant" for c in comparisons)


def gate(d_p95_ms, x_fps, fps):
    return {"unpaced_d_p95_ms": d_p95_ms, "period_ms": 1000 / fps, "paced_x_fps": x_fps,
            "target_fps": fps, "d_pass": d_p95_ms < 1000 / fps, "x_pass": x_fps >= HOLD * fps,
            "pass": d_p95_ms < 1000 / fps and x_fps >= HOLD * fps}

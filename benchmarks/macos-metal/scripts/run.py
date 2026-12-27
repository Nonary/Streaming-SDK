#!/usr/bin/env python3
"""Run the approved benchmark: validity checks, timer check, gates, pilot, full run, summary.

    /usr/bin/python3 -B run.py                 real run (leave the Mac idle and unlocked)
    /usr/bin/python3 -B run.py --dry-run       flow test with very short durations

    /usr/bin/python3 -B run.py --variants=X,F,M --until=pilot
    /usr/bin/python3 -B run.py --variants=X,F,M --clips=1440p60,1440p120,4k60,4k120

Rerun the same command to resume: finished blocks are kept, unfinished ones are redone.
Stdlib only. Every player process and caffeinate are stopped on any exit.
"""
import argparse
import ctypes
import datetime
import hashlib
import json
import os
import platform
import random
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
B = Path(os.environ.get("BENCH_WORK", Path(__file__).resolve().parent.parent / "work")).resolve()
sys.path.insert(0, str(HERE))
import analysis as A  # noqa: E402

PLAYER = B / "app/MacOS/standalone-client"
FRAMEWORKS = str(B / "app/Frameworks")
DEMO = REPO / "runtime/assets/demo-4k60.h264au"
DISPLAY = (3440, 1440, 165)
# mode: (width, height, fps, clip)
MODES = {
    "1440p60": (2560, 1440, 60, "1440p60-8"),
    "1440p120": (2560, 1440, 120, "1440p120-8"),
    "4k60": (3840, 2160, 60, "4k60-8"),
    "4k120": (3840, 2160, 120, "4k120-8"),
    "4k90": (3840, 2160, 90, "4k120-8"),   # the 4K120 clip re-timed; never stands in for 4K120
}
UNPACED = [(size, depth, v) for size in ("1440p", "4k") for depth, vs in
           ((8, ("D", "T", "Tr", "E")), (10, ("D", "T", "E"))) for v in vs]


class Settings:
    def __init__(self, dry):
        self.warmup_s, self.measure_s, self.cooldown_s = (0.5, 1.0, 0.3) if dry else (5, 20, 5)
        self.unpaced_warmup, self.unpaced_frames = (10, 30) if dry else (120, 1200)
        self.timer_pairs, self.pilot_pairs = (1, 1) if dry else (3, 3)
        self.blocks, self.max_blocks = (1, 2) if dry else (5, 10)
        self.idle_s = 0.3 if dry else 4
        self.bg_limit, self.attempts = 5.0, 4


class Stop(Exception):
    pass


# ---------------------------------------------------------------- machine state
def sh(*args):
    return subprocess.run(args, capture_output=True, text=True, timeout=30).stdout


def cpu_ticks():
    lib = ctypes.CDLL("/usr/lib/libSystem.B.dylib")
    lib.mach_host_self.restype = ctypes.c_uint
    info, count = (ctypes.c_uint * 4)(), ctypes.c_uint(4)
    if lib.host_statistics(lib.mach_host_self(), 3, info, ctypes.byref(count)) != 0:
        raise Stop("host_statistics failed")
    return list(info)  # user, system, idle, nice


def busy_percent(seconds):
    a = cpu_ticks()
    time.sleep(seconds)
    d = [(y - x) & 0xFFFFFFFF for x, y in zip(a, cpu_ticks())]
    return 100 * (d[0] + d[1] + d[3]) / max(sum(d), 1)


def thermal_state():
    """NSProcessInfo.thermalState: 0 nominal, 1 fair, 2 serious, 3 critical."""
    objc = ctypes.CDLL("/usr/lib/libobjc.A.dylib")
    ctypes.CDLL("/System/Library/Frameworks/Foundation.framework/Foundation")
    objc.objc_getClass.restype = objc.sel_registerName.restype = ctypes.c_void_p
    objc.objc_getClass.argtypes = objc.sel_registerName.argtypes = [ctypes.c_char_p]
    address = ctypes.cast(objc.objc_msgSend, ctypes.c_void_p).value
    obj = ctypes.CFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p, ctypes.c_void_p)(address)
    num = ctypes.CFUNCTYPE(ctypes.c_long, ctypes.c_void_p, ctypes.c_void_p)(address)
    info = obj(objc.objc_getClass(b"NSProcessInfo"), objc.sel_registerName(b"processInfo"))
    return num(info, objc.sel_registerName(b"thermalState"))


def power_state():
    low = [l.split()[-1] for l in sh("/usr/bin/pmset", "-g").splitlines() if "lowpowermode" in l]
    return {"ac": "AC Power" in sh("/usr/bin/pmset", "-g", "batt"), "low_power": low == ["1"],
            "screen_locked": "CGSSessionScreenIsLocked" in sh("/usr/sbin/ioreg", "-n", "Root", "-d1", "-a")}


# ---------------------------------------------------------------- runner
class Bench:
    def __init__(self, args):
        self.args = args
        self.dry = args.dry_run
        self.metal = "M" in args.variants
        self.s = Settings(self.dry)
        self.s.bg_limit = args.bg_limit
        default_results = "results-metal" if self.metal else "results"
        if self.dry:
            default_results += "-dryrun"
        self.results = Path(args.results or B / default_results).resolve()
        self.results.mkdir(parents=True, exist_ok=True)
        self.children = []
        self.home = tempfile.mkdtemp(prefix="bench-home-")
        self.timers = "on"
        self.started = time.monotonic()

    def log(self, text):
        t = int(time.monotonic() - self.started)
        line = f"[{t // 60:3d}:{t % 60:02d}] {'DRY ' if self.dry else ''}{text}"
        print(line, flush=True)
        with open(self.results / "progress.log", "a") as f:
            f.write(line + "\n")

    def env(self):
        env = {k: v for k, v in os.environ.items() if not k.startswith(("DYLD_", "SDL_", "MTL_", "METAL_"))}
        env.update(HOME=self.home, XDG_CONFIG_HOME=self.home + "/config", SDL_AUDIODRIVER="dummy")
        if self.args.headless:
            env["SDL_VIDEODRIVER"] = "dummy"
        return env

    def spawn(self, command, timeout, **kw):
        child = subprocess.Popen(command, env=self.env(), start_new_session=True,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, **kw)
        self.children.append(child)
        try:
            out, _ = child.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            self.kill(child)
            out, _ = child.communicate()
            self.children.remove(child)
            return None, out + f"\nTimed out after {timeout:.0f} s"
        self.children.remove(child)
        return child.returncode, out

    def kill(self, child):
        if child.poll() is None:
            for sig in (signal.SIGTERM, signal.SIGKILL):
                try:
                    os.killpg(child.pid, sig)
                    child.wait(timeout=3)
                    break
                except subprocess.TimeoutExpired:
                    continue
                except ProcessLookupError:
                    break

    def close(self):
        for child in list(self.children):
            self.kill(child)
        shutil.rmtree(self.home, ignore_errors=True)

    def player(self, out, clip, variant, w, h, fps, profile, extra=(), timeout=900):
        out.parent.mkdir(parents=True, exist_ok=True)
        tmp = out.with_suffix(".tmp")
        code, text = self.spawn([str(PLAYER), "bench-video", str(clip), f"--variant={variant}",
                                 f"--mode={w}x{h}x{fps}", f"--profile={profile}", f"--out={tmp}",
                                 *extra], timeout)
        out.with_suffix(".log").write_text(text)
        if tmp.exists():
            os.replace(tmp, out)
        if code != 0 or not out.exists():
            raise Stop(f"player failed ({code}) for {out.name}:\n{text[-2000:]}")
        return json.loads(out.read_text())

    # ---- one measured run described by a spec
    def run_spec(self, spec, out):
        s = self.s
        variant = spec["variant"]
        if spec["kind"] in ("speed_decode", "paced"):
            w, h, fps, clip = MODES[spec["mode"]]
            path, profile = self.clips[clip]["file"], "hevc"
            if spec["kind"] == "paced":
                frames, warmup = round(s.measure_s * fps), round(s.warmup_s * fps)
            else:
                frames, warmup = s.unpaced_frames, s.unpaced_warmup
        elif spec["kind"] == "early":
            w, h, fps, path, profile = 3840, 2160, 60, DEMO, "h264"
            frames, warmup = s.unpaced_frames, s.unpaced_warmup
        else:
            fps = 120
            size, depth = spec["size"], spec["depth"]
            clip = self.clips[f"{size}120-{depth}"]
            w, h, path = clip["width"], clip["height"], clip["file"]
            profile = "hevc10" if depth == 10 else "hevc"
            frames, warmup = s.unpaced_frames, s.unpaced_warmup
        timers = spec.get("timers", self.timers)
        ticks = cpu_ticks()
        try:
            run = self.player(out, path, variant, w, h, fps, profile,
                              [f"--frames={frames}", f"--warmup-frames={warmup}", f"--timers={timers}"],
                              timeout=(frames + warmup) / 10 + 90)
            d = [(y - x) & 0xFFFFFFFF for x, y in zip(ticks, cpu_ticks())]
            bad = A.check_run(run, {"frameworks": FRAMEWORKS, "display": DISPLAY,
                                    "headless": self.args.headless})
            if run["variant"] != variant or run["mode"] != [w, h, fps]:
                bad.append(f"unexpected run identity {run['variant']} {run['mode']}")
            if bad:
                raise Stop("; ".join(bad))
            metrics = A.run_metrics(run)
            if self.metal and spec["kind"] == "paced":
                metrics["window"] = {key: run["details"][key] for key in A.MATCHED_WINDOW_FIELDS}
        except (Stop, KeyError, TypeError, ValueError, ArithmeticError, IndexError) as exc:
            raise Stop(f"INVALID run {out}: {exc}") from exc
        # Whole machine over the player's lifetime, less the player and its decoder service.
        total = os.cpu_count() * (d[0] + d[1] + d[3]) / max(sum(d), 1)
        own = metrics["player"]["cpu_cores"] + (metrics["service"] or {"cpu_cores": 0})["cpu_cores"]
        metrics["other_load_cores_approx"] = total - own
        focus = run["details"].get("window_flags_end", 0x200) & A.WINDOW_FOCUS
        if not focus and not self.args.headless:
            metrics["warning"] = "window did not have input focus"
        return metrics

    # ---- an atomic block: finished blocks are reused, disturbed ones repeated
    def block(self, phase, name, specs, shuffle=True, gated=True):
        folder = self.results / phase / name
        done = folder / "block.json"
        if done.exists():
            saved = json.loads(done.read_text())
            if sorted(saved["runs"]) == sorted(s["id"] for s in specs):
                self.log(f"{phase}/{name}: already done, keeping")
                return saved
            raise Stop(f"{done} does not match the planned runs; use a new --results directory")
        folder.mkdir(parents=True, exist_ok=True)
        repeats = []
        previous = [int(p.name.split("-")[1]) for p in folder.glob("attempt-*") if p.is_dir()]
        first_attempt = max(previous, default=0) + 1
        for attempt in range(first_attempt, first_attempt + self.s.attempts):
            attempt_dir = folder / f"attempt-{attempt}"
            attempt_dir.mkdir()
            order = list(specs)
            if shuffle:
                random.Random(f"{self.seed}:{phase}:{name}:{attempt}").shuffle(order)
            runs, environment = {}, []
            saved = {"name": f"{phase}/{name}", "order": [s["id"] for s in order],
                     "runs": runs, "environment": environment, "attempt": attempt, "repeats": list(repeats)}
            record = attempt_dir / "attempt.json"

            def save_attempt(status, reason=None):
                saved.update(status=status, reason=reason)
                write_json(record, saved)

            save_attempt("in progress")
            problem = None
            try:
                baseline = self.wait_for_nominal()
                for i, spec in enumerate(order, 1):
                    time.sleep(max(0, self.s.cooldown_s - self.s.idle_s))
                    readings = []
                    before = self.wait_for_quiet(readings) if gated else busy_percent(self.s.idle_s)
                    thermal = thermal_state()
                    entry = {"id": spec["id"], "idle_busy_before": before, "idle_readings": readings,
                             "thermal_before": thermal, "time": datetime.datetime.now().isoformat(timespec="seconds")}
                    environment.append(entry)
                    save_attempt("in progress")
                    problem = self.disturbed(baseline, thermal, before) if gated else None
                    if problem:
                        break
                    self.log(f"{phase}/{name}: run {i}/{len(order)} {spec['id']} (idle CPU {before:.1f}%)")
                    try:
                        metrics = self.run_spec(spec, attempt_dir / f"{spec['id']}.json")
                        runs[spec["id"]] = metrics
                        entry["other_load_cores_approx"] = metrics["other_load_cores_approx"]
                        if "warning" in metrics:
                            self.log(f"{spec['id']}: {metrics['warning']}")
                    finally:
                        entry["thermal_after"] = thermal_state()
                    problem = self.disturbed(baseline, entry["thermal_after"], 0) if gated else None
                    save_attempt("in progress")
                    if problem:
                        break
                if not problem and gated:
                    time.sleep(max(0, self.s.cooldown_s - self.s.idle_s))
                    problem = self.disturbed(baseline, thermal_state(), 0)
                if not problem and self.metal and phase in ("pilot", "full"):
                    for mode in dict.fromkeys(spec["mode"] for spec in specs if spec["kind"] == "paced"):
                        details = {v: runs[f"{v}-{mode}"]["window"] for v in A.PACED}
                        bad = A.window_mismatches(details)
                        if bad:
                            raise Stop(f"INVALID {mode} block window: " + "; ".join(bad))
            except (Stop, KeyboardInterrupt) as exc:
                save_attempt("invalid", str(exc) or "interrupted")
                raise
            if not problem:
                save_attempt("complete")
                write_json(done, saved)
                return saved
            save_attempt("invalid", problem)
            repeats.append(problem)
            self.log(f"{phase}/{name}: repeating block, {problem} (attempt {attempt})")
            if len(repeats) < self.s.attempts:
                time.sleep(1 if self.dry else 60)
        raise Stop(f"{phase}/{name} was disturbed {self.s.attempts} times: {repeats}. "
                   "Close other apps and agents, then rerun to resume.")

    def disturbed(self, baseline, thermal, busy):
        if self.dry:
            return None  # recorded, never gating: the Mac is in use
        if thermal != baseline:
            return f"thermal state changed from {baseline} to {thermal}"
        if busy > self.s.bg_limit:
            return f"background CPU {busy:.1f}% exceeded {self.s.bg_limit}%"
        return None

    def wait_for_quiet(self, readings):
        """Wait out other work on the Mac instead of failing the block; every reading is recorded."""
        end = time.monotonic() + (0 if self.dry else 900)
        while True:
            busy = busy_percent(self.s.idle_s)
            readings.append(busy)
            if busy <= self.s.bg_limit or time.monotonic() >= end:
                return busy
            time.sleep(6)

    def wait_for_nominal(self):
        for _ in range(60):
            state = thermal_state()
            if state == 0 or self.dry:
                return state
            self.log(f"thermal state {state}, waiting to cool")
            time.sleep(10)
        raise Stop("thermal state did not return to nominal within 10 minutes")

    # ---- setup and untimed validity checks
    def setup(self):
        manifest = json.loads((B / "clips/manifest.json").read_text())
        self.clips = {c["name"]: c for c in manifest["clips"]}
        for c in manifest["clips"]:
            c["file"] = str(B / "clips" / f"{c['name']}.h265au")  # the folder may be moved
            if sha(c["file"]) != c["sha256"] or not all(c["checks"].values()):
                raise Stop(f"clip {c['name']} does not match its manifest")
        identity = {"player": sha(PLAYER), "clips": {n: c["sha256"] for n, c in self.clips.items()},
                    "dry_run": self.dry, "headless": self.args.headless,
                    "modes": self.args.modes, "force_fail": self.args.force_fail}
        if self.metal or self.args.clips:
            identity.update(variants=self.args.variants, selected_clips=self.args.clips)
        if self.metal:
            identity["bg_limit"] = self.s.bg_limit
        path = self.results / "state.json"
        if path.exists():
            state = json.loads(path.read_text())
            if state["identity"] != identity or (self.args.seed not in (None, state["seed"])):
                raise Stop(f"{path} is from a different binary, clips or options; use a new --results")
        else:
            seed = self.args.seed if self.args.seed is not None else random.SystemRandom().randrange(2**31)
            state = {"identity": identity, "seed": seed,
                     "created": datetime.datetime.now().isoformat(timespec="seconds")}
            path.write_text(json.dumps(state, indent=1))
        self.seed, self.state = state["seed"], state
        self.log(f"results in {self.results}, seed {self.seed}")
        power = power_state()
        self.machine = {"chip": sh("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string").strip(),
                        "macos": platform.mac_ver()[0], "power": power, "thermal": thermal_state()}
        if not self.dry and (not power["ac"] or power["low_power"] or power["screen_locked"]):
            raise Stop(f"need AC power, Low Power Mode off and an unlocked screen: {power}")
        busy = sh("/bin/ps", "-Aceo", "pcpu,comm", "-r").splitlines()[1:6]
        self.log("busiest processes now: " + "; ".join(" ".join(l.split()) for l in busy))

    def preflight(self):
        path = self.results / "preflight.json"
        if path.exists():
            self.log("validity checks: already done, keeping")
            return json.loads(path.read_text())
        attempt = Path(tempfile.mkdtemp(prefix="attempt-", dir=self.results))
        self.log(f"validity checks in {attempt}")
        self.log("validity: decode-hardware.sh")
        code, text = self.spawn(["/bin/sh", str(REPO / "modules/client/tests/decode-hardware.sh"),
                                 str(PLAYER)], 300)
        (attempt / "decode-hardware.log").write_text(text)
        if code != 0:
            raise Stop("decode-hardware.sh failed:\n" + text[-2000:])
        clips = [(n, c["file"], c["width"], c["height"], c["fps"],
                  "hevc10" if c["depth"] == 10 else "hevc") for n, c in self.clips.items()]
        if self.metal:
            selected = {MODES[mode][3] for mode in self.args.clips}
            clips = [clip for clip in clips if clip[0] in selected]
        else:
            clips.append(("demo-4k60", str(DEMO), 3840, 2160, 60, "h264"))
        hashes = {}
        for name, file, w, h, fps, profile in clips:
            pair = {}
            for decoder in ("hardware", "software"):
                self.log(f"validity: {decoder} hash of {name}")
                r = self.player(attempt / "hash" / f"{name}-{decoder}.json", file, "hash",
                                w, h, fps, profile, [f"--decoder={decoder}"])
                want = decoder == "hardware"
                if (r["decoded"] != r["units"] or r["hardware"] != want
                        or r["hardware_frames"] != (r["units"] if want else 0)
                        or r["leases"]["acquired"] != r["leases"]["released"]):
                    raise Stop(f"hash run of {name} ({decoder}) failed its counts: {r['decoded']}/{r['units']}")
                pair[decoder] = {"sha256": r["sha256"], "frames": r["decoded"], "leases": r["leases"],
                                 "source_format": r["source_format"]}
            pair["match"] = pair["hardware"]["sha256"] == pair["software"]["sha256"]
            hashes[name] = pair
            if not pair["match"]:
                raise Stop(f"software and hardware hashes differ for {name}")
        out = {"decode_hardware_sh": "pass", "hashes": hashes}
        path.write_text(json.dumps(out, indent=1))
        return out

    # ---- step 1: timer overhead, and an early unpaced look
    def timer_check(self):
        history = []
        variants = ("F", "M") if self.metal else ("F",)
        mode = ("4k60" if not self.metal or "4k60" in self.args.clips else self.args.clips[0])
        for level in ("on", "reduced"):
            passed = []
            for variant in variants:
                diffs = []
                for i in range(self.s.timer_pairs):
                    pair = (level, "off") if i % 2 == 0 else ("off", level)
                    specs = [{"id": f"{variant}-{t}", "kind": "paced", "variant": variant,
                              "mode": mode, "timers": t} for t in pair]
                    prefix = f"{variant}-" if self.metal else ""
                    runs = self.block("timers", f"{prefix}{level}-pair{i + 1}", specs, shuffle=False)["runs"]
                    on = runs[f"{variant}-{level}"]["player"]["cpu_s"]
                    off = runs[f"{variant}-off"]["player"]["cpu_s"]
                    if on <= 0:
                        raise Stop(f"timer check for {variant} got zero CPU time")
                    diffs.append(100 * (on - off) / on)
                median = statistics.median(diffs)
                passed.append(abs(median) <= 2)
                entry = {"level": level, "percent_differences": diffs, "median": median, "pass": passed[-1]}
                if self.metal:
                    entry.update(variant=variant, mode=mode)
                history.append(entry)
                self.log(f"timer check ({variant}, {mode}, {level}): median CPU difference {median:+.2f}%")
            if all(passed) or self.dry:
                self.timers = level
                return history
        raise Stop(f"timers change CPU by more than 2% even when reduced: {history}")

    def early_look(self):
        specs = [{"id": v, "kind": "early", "variant": v} for v in ("D", "T", "Tr", "E")]
        return self.block("early", "demo-4k60", specs, shuffle=False)["runs"]

    # ---- step 3
    def gates(self, modes):
        gates = {}
        queue = [m for m in MODES if m in modes and m != "4k90"]
        for mode in queue:
            _, _, fps, _ = MODES[mode]
            size = "4k" if mode.startswith("4k") else "1440p"
            specs = [{"id": "D", "kind": "unpaced", "variant": "D", "size": size, "depth": 8},
                     {"id": "X", "kind": "paced", "variant": "X", "mode": mode}]
            if self.metal:
                specs[0].update(kind="speed_decode", mode=mode)
            runs = self.block("gates", mode, specs, shuffle=False)["runs"]
            x_fps = runs["X"]["achieved_fps"]
            if mode in self.args.force_fail:
                x_fps = 0.0
            gates[mode] = A.gate(runs["D"]["stages_ms"]["frame_wall"]["p95"], x_fps, fps)
            self.log(f"gate {mode}: D p95 {gates[mode]['unpaced_d_p95_ms']:.2f} ms, X {x_fps:.2f} fps -> "
                     + ("pass" if gates[mode]["pass"] else "FAIL"))
            if not self.metal and mode == "4k120" and not gates[mode]["pass"]:
                queue.append("4k90")  # only for a failed 4K120
        return gates

    # ---- steps 4 and 5
    def paced_specs(self, modes, pair=""):
        return [{"id": f"{v}-{m}{pair}", "kind": "paced", "variant": v, "mode": m}
                for m in modes for v in self.args.variants]

    def pilot(self, passed):
        if self.metal:
            if not passed:
                return {"modes": [], "comparisons": {}, "stop": False}
            block = self.block("pilot", "block1", self.paced_specs(passed))
            return {"modes": passed, "comparisons": {m: A.compare_metal([block], m, self.seed) for m in passed},
                    "stop": False}
        high = next((m for m in ("4k120", "4k90") if m in passed), None)
        modes = [m for m in ("4k60", high) if m in passed]
        if not modes:
            return {"modes": [], "comparisons": {}, "stop": False, "note": "no 4K mode passed its gate"}
        specs = [s for i in range(self.s.pilot_pairs) for s in self.paced_specs(modes, f"-p{i + 1}")]
        runs = self.block("pilot", "pairs", specs)["runs"]
        out = {}
        for m in modes:
            pick = lambda v: [runs[f"{v}-{m}-p{i + 1}"] for i in range(self.s.pilot_pairs)]
            out[m] = A.compare(pick("X"), pick("F"), MODES[m][2], self.seed)
            self.log(f"pilot {m}: {out[m]['verdict']}")
        return {"modes": modes, "comparisons": out, "stop": A.pilot_stops(list(out.values()))}

    def full(self, passed):
        if self.metal:
            if not passed:
                return [], {}
            unpaced = [{"id": f"{v}-{size}-8", "kind": "unpaced", "variant": v, "size": size, "depth": 8}
                       for size, depth, v in UNPACED if depth == 8]
            blocks = [self.block("full", f"block{i}", self.paced_specs(passed) + unpaced)
                      for i in range(1, self.s.blocks + 1)]
            # The plan's rule: a mode whose F-X verdict is ambiguous goes to ten blocks.
            baseline = lambda m, bs: A.compare([b["runs"][f"X-{m}"] for b in bs],
                                               [b["runs"][f"F-{m}"] for b in bs], MODES[m][2], self.seed)
            self.baseline = {m: baseline(m, blocks) for m in passed}
            unclear = [m for m in passed if self.baseline[m]["ambiguous"]]
            extra = []
            if unclear:
                self.log(f"ambiguous: {', '.join(unclear)}; extending to {self.s.max_blocks} blocks")
                extra = [self.block("full", f"extra{i}", self.paced_specs(unclear))
                         for i in range(self.s.blocks + 1, self.s.max_blocks + 1)]
            for m in unclear:
                self.baseline[m] = baseline(m, blocks + extra)
                if self.baseline[m]["ambiguous"]:
                    self.baseline[m]["verdict"] = f"inconclusive (leaning {self.baseline[m]['verdict']})"
            return blocks, {m: A.compare_metal(blocks + (extra if m in unclear else []), m, self.seed)
                            for m in passed}
        modes = [m for m in MODES if m in passed]
        unpaced = [{"id": f"{v}-{size}-{depth}", "kind": "unpaced", "variant": v, "size": size,
                    "depth": depth} for size, depth, v in UNPACED]
        blocks = []
        for i in range(1, self.s.blocks + 1):
            self.log(f"full run block {i}/{self.s.blocks}")
            blocks.append(self.block("full", f"block{i}", self.paced_specs(modes) + unpaced))
        compare = lambda m, bs: A.compare([b["runs"][f"X-{m}"] for b in bs],
                                          [b["runs"][f"F-{m}"] for b in bs], MODES[m][2], self.seed)
        results = {m: compare(m, blocks) for m in modes}
        ambiguous = [m for m in modes if results[m]["ambiguous"]]
        if ambiguous:
            self.log(f"ambiguous: {', '.join(ambiguous)}; extending to {self.s.max_blocks} blocks")
            extra = [self.block("full", f"extra{i}", self.paced_specs(ambiguous))
                     for i in range(self.s.blocks + 1, self.s.max_blocks + 1)]
            for m in ambiguous:
                results[m] = compare(m, blocks + extra)
                if results[m]["ambiguous"]:
                    results[m]["verdict"] = f"inconclusive (leaning {results[m]['verdict']})"
        return blocks, results


def write_json(path, value):
    pending = path.with_suffix(".tmp")
    pending.write_text(json.dumps(value, indent=1))
    pending.replace(path)


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ---------------------------------------------------------------- summary
def unpaced_summary(blocks, seed, depths=(8, 10)):
    out, contrasts = {}, {}
    ids = [f"{v}-{size}-{depth}" for size, depth, v in UNPACED if depth in depths]
    for key in ids:
        runs = [b["runs"][key] for b in blocks]
        med = lambda f: statistics.median(map(f, runs))
        out[key] = {
            "frame_wall_p50_ms": med(lambda r: r["stages_ms"]["frame_wall"]["p50"]),
            "frame_wall_p95_ms": med(lambda r: r["stages_ms"]["frame_wall"]["p95"]),
            "player_cpu_ms_per_frame": med(lambda r: r["player"]["cpu_ms_per_frame"]),
            "service_cpu_ms_per_frame": med(lambda r: r["service"]["cpu_ms_per_frame"])
            if all(r["service"] for r in runs) else None,
        }
    for size in ("1440p", "4k"):
        for depth in depths:
            names = [("T-D (download with allocation and release)", "T", "D"),
                     ("E-T (planar export)" if depth == 8 else "E-T (format conversion)", "E", "T")]
            if depth == 8:
                names.insert(1, ("T-Tr (buffer reuse)", "T", "Tr"))
            for label, a, b in names:
                series = lambda v, f: [f(x["runs"][f"{v}-{size}-{depth}"]) for x in blocks]
                wall = lambda r: r["stages_ms"]["frame_wall"]["mean"]
                cpu = lambda r: r["player"]["cpu_ms_per_frame"]
                contrasts[f"{size} {depth}-bit {label}"] = {
                    "frame_wall_mean_ms": A.paired(series(a, wall), series(b, wall), seed),
                    "player_cpu_ms_per_frame": A.paired(series(a, cpu), series(b, cpu), seed)}
    return out, contrasts


def drift(blocks):
    """Relative change from the first block to the last, per run id."""
    out = {}
    for key, first in blocks[0]["runs"].items():
        last = blocks[-1]["runs"].get(key)
        if last:
            a, b = first["player"]["cpu_cores"], last["player"]["cpu_cores"]
            pct = 100 * (b - a) / a if a else 0.0
            out[key] = {"first_cores": a, "last_cores": b, "change_percent": pct, "flag": abs(pct) > 5}
    return out


def markdown(s):
    L = ["# Benchmark summary", ""]
    if s["dry_run"]:
        L += ["**DRY RUN. Very short durations on a busy Mac: none of these numbers are measurements.**", ""]
    L += [f"Seed {s['seed']}. {s['machine']['chip']}, macOS {s['machine']['macos']}. "
          f"Timers: {s.get('timer_level')}. Status: {s['status']}.", ""]
    if "preflight" in s:
        L += ["Software and hardware hashes match: " + ", ".join(s["preflight"]["hashes"]), ""]
    if "gates" in s:
        L += ["## Speed gates", "", "| Mode | D p95 ms | Period ms | X fps | Result |", "|---|---|---|---|---|"]
        L += [f"| {m} | {g['unpaced_d_p95_ms']:.2f} | {g['period_ms']:.2f} | {g['paced_x_fps']:.2f} | "
              f"{'pass' if g['pass'] else 'FAIL: unpaced only'} |" for m, g in s["gates"].items()]
        L.append("")
    for title, table in (("Pilot", s.get("pilot", {}).get("comparisons")), ("Full run", s.get("full"))):
        if table and s.get("metal"):
            L += [f"## {title} paired Metal comparisons", "",
                  "F−M measures the whole renderer change, including import, shader and batching.",
                  "Draw and present are summed per frame before taking the run p95.",
                  "GPU time is not measured. Late means the present call returned late, not that the "
                  "display showed the picture late.", "",
                  "| Mode | Contrast | Metric | Median | Range | Rough 95% interval | Paired values |",
                  "|---|---|---|---|---|---|---|"]
            for mode, contrasts in table.items():
                for contrast, metrics in contrasts.items():
                    for metric, values in metrics.items():
                        if metric == "description":
                            continue
                        bounds = lambda key: " to ".join(f"{n:.3f}" for n in values[key])
                        pairs = ", ".join(f"{n:.3f}" for n in values["values"])
                        L.append(f"| {mode} | {contrast} | {metric} | {values['median']:.3f} | "
                                 f"{bounds('range')} | "
                                 f"{bounds('interval_rough') if values['interval_rough'] else 'n=1'} | {pairs} |")
            L.append("")
        elif table:
            L += [f"## {title}: paced F-X (estimated avoidable cost)", "",
                  "| Mode | CPU cores median (range) [rough interval] | Late points | Copy p95 ms / period | "
                  "F fps / X fps | n | Verdict |", "|---|---|---|---|---|---|---|"]
            for m, c in table.items():
                cpu = c["estimated_avoidable_cpu_cores"]
                L.append(f"| {m} | {cpu['median']:.3f} ({cpu['range'][0]:.3f} to {cpu['range'][1]:.3f}) "
                         f"[{', '.join(f'{x:.3f}' for x in cpu['interval_rough'] or []) or 'n=1'}] | "
                         f"{c['late_points']['median']:.3f} | {c['copy_stage_p95_ms']['median']:.2f} / "
                         f"{c['frame_period_ms']:.2f} | {c['f_fps_median']:.2f} / {c['x_fps_median']:.2f} | "
                         f"{cpu['n']} | {c['verdict']} |")
            L.append("")
    if s.get("pilot", {}).get("stop"):
        L += ["Pilot stop rule met: both 4K comparisons are unimportant. This applies only to the tested rates.", ""]
    if "unpaced" in s:
        L += ["## Unpaced (medians over blocks)", "",
              "| Run | Frame p50 ms | Frame p95 ms | Player CPU ms/frame | Service CPU ms/frame |",
              "|---|---|---|---|---|"]
        for k, u in s["unpaced"].items():
            svc = u["service_cpu_ms_per_frame"]
            L.append(f"| {k} | {u['frame_wall_p50_ms']:.3f} | {u['frame_wall_p95_ms']:.3f} | "
                     f"{u['player_cpu_ms_per_frame']:.3f} | {'n/a' if svc is None else f'{svc:.3f}'} |")
        L += ["", "| Paired difference | Wall ms median (range) | Player CPU ms median (range) |", "|---|---|---|"]
        for k, c in s["contrasts"].items():
            cell = lambda d: f"{d['median']:.3f} ({d['range'][0]:.3f} to {d['range'][1]:.3f})"
            L.append(f"| {k} | {cell(c['frame_wall_mean_ms'])} | {cell(c['player_cpu_ms_per_frame'])} |")
        L.append("")
    if s.get("invalid_attempts"):
        L += ["## Invalid attempts", ""]
        for entry in s["invalid_attempts"]:
            L.append(f"- {entry['path']}: {entry['reason']}")
        L.append("")
    if s.get("recommendation"):
        L += [s["recommendation"], ""]
    if "drift" in s:
        flagged = [k for k, d in s["drift"].items() if d["flag"]]
        L += [f"Drift, first to last block (>5% player CPU): {', '.join(flagged) or 'none'}.", ""]
    L += ["Per-run stage p50/p95/p99, backlog, calculated bytes and VideoToolbox service CPU are in "
          "each block.json. Raw per-frame data and player logs are in the attempt folders.", ""]
    return "\n".join(L)


def execute(bench, s):
    def save():
        s["invalid_attempts"] = invalid_attempts(bench.results)
        (bench.results / "summary.json").write_text(json.dumps(s, indent=1))
        (bench.results / "summary.md").write_text(markdown(s))

    bench.setup()
    s.update(seed=bench.seed, machine=bench.machine, status="in progress", metal=bench.metal)
    modes = bench.args.clips or (bench.args.modes.split(",") if bench.args.modes
                                 else [m for m in MODES if m != "4k90"])
    s["preflight"] = bench.preflight()
    save()
    s["timer_check"] = bench.timer_check()
    s["timer_level"] = bench.timers
    if not bench.metal:
        s["early_look_bundled_4k_h264"] = bench.early_look()
    save()
    s["gates"] = bench.gates(modes)
    passed = [m for m, g in s["gates"].items() if g["pass"]]
    save()
    s["pilot"] = bench.pilot(passed)
    s["background_limit_percent"] = bench.s.bg_limit
    save()
    if bench.args.until == "pilot":
        s["status"] = "complete through the pilot"
        save()
        return
    if s["pilot"]["stop"]:
        bench.log("pilot stop rule met" + ("; continuing anyway because this is a dry run" if bench.dry else ""))
        if not bench.dry:
            s["status"] = "complete: stopped after pilot"
            save()
            return
    blocks, s["full"] = bench.full(passed)
    if bench.metal:
        if blocks:
            s["drift"] = drift(blocks)
            s["baseline_f_minus_x"] = bench.baseline
            s["unpaced"], s["contrasts"] = unpaced_summary(blocks, bench.seed, (8,))
        s["status"] = "complete" if blocks else "complete: no mode passed the speed gates"
        save()
        return
    s["unpaced"], s["contrasts"] = unpaced_summary(blocks, bench.seed)
    s["drift"] = drift(blocks)
    share = []
    for size in ("1440p", "4k"):
        d = s["contrasts"][f"{size} 8-bit T-D (download with allocation and release)"]
        r = s["contrasts"][f"{size} 8-bit T-Tr (buffer reuse)"]
        total = d["player_cpu_ms_per_frame"]["median"]
        if total > 0:
            share.append(r["player_cpu_ms_per_frame"]["median"] / total)
    if share and min(share) > 0.5:
        s["recommendation"] = ("Tr recovers most of T-D: recommend buffer reuse first, after confirming "
                               "it in the full player.")
    s["status"] = "complete"
    save()


def invalid_attempts(results):
    attempts = []
    for path in sorted(results.glob("*/*/attempt-*/attempt.json")):
        attempt = json.loads(path.read_text())
        done = path.parent.parent / "block.json"
        if (attempt["status"] == "complete" and done.exists()
                and json.loads(done.read_text())["attempt"] == attempt["attempt"]):
            continue
        attempts.append({"path": str(path.parent.relative_to(results)),
                         "reason": attempt["reason"] or "attempt interrupted before completion"})
    return attempts


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--dry-run", action="store_true", help="very short durations; never measurements")
    p.add_argument("--seed", type=int)
    p.add_argument("--variants", default="X,F", help="paced variants, X,F or X,F,M")
    p.add_argument("--clips", default="", help="comma-separated modes: 1440p60,1440p120,4k60,4k120")
    p.add_argument("--bg-limit", type=float, default=30.0,
                   help="idle CPU limit in percent; the plan's 5 was below this Mac's steady 7-12")
    p.add_argument("--until", choices=["pilot"], help="stop after the pilot")
    p.add_argument("--results", help="output directory (default results/ or results-dryrun/)")
    p.add_argument("--headless", action="store_true", help="dry run only: no windows (SDL dummy video)")
    p.add_argument("--modes", default="", help="dry run only: comma list from " + ",".join(MODES))
    p.add_argument("--force-fail", default="", help="dry run only: comma list of modes to fail at the gate")
    args = p.parse_args()
    if not args.dry_run and (args.headless or args.modes or args.force_fail):
        p.error("--headless, --modes and --force-fail are for --dry-run only")
    args.force_fail = [m for m in args.force_fail.split(",") if m]
    variants = [v.strip().upper() for v in args.variants.split(",")]
    if sorted(variants) not in (["F", "X"], ["F", "M", "X"]):
        p.error("--variants must select X,F or X,F,M")
    args.variants = [v for v in A.PACED if v in variants]
    modes = [m for m in MODES if m != "4k90"]
    args.clips = [m.strip().lower().removesuffix("-8") for m in args.clips.split(",") if m.strip()]
    if args.clips and (args.modes or len(set(args.clips)) != len(args.clips)
                       or any(m not in modes for m in args.clips)):
        p.error("--clips needs unique 8-bit modes and cannot be combined with --modes")
    if "M" in args.variants:
        if args.headless or args.modes:
            p.error("M needs a Metal window and uses --clips for mode selection")
        args.clips = args.clips or modes

    def interrupted(number, _):
        raise KeyboardInterrupt(f"signal {number}")

    for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
        signal.signal(sig, interrupted)
    bench = Bench(args)
    summary = {"dry_run": args.dry_run}
    awake = subprocess.Popen(["/usr/bin/caffeinate", "-d", "-i", "-w", str(os.getpid())])
    try:
        execute(bench, summary)
        bench.log(f"done: {bench.results / 'summary.md'}")
        return 0
    except (Stop, KeyboardInterrupt) as e:
        bench.log(f"STOPPED: {e or 'interrupted'}. Rerun the same command to resume.")
        if "machine" in summary:
            summary.update(status=f"stopped: {e or 'interrupted'}", invalid_attempts=invalid_attempts(bench.results))
            (bench.results / "summary.json").write_text(json.dumps(summary, indent=1))
            (bench.results / "summary.md").write_text(markdown(summary))
        return 1
    finally:
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
            signal.signal(sig, signal.SIG_IGN)
        bench.close()
        awake.terminate()
        awake.wait()


if __name__ == "__main__":
    sys.exit(main())

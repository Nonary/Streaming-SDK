import copy
import json
from pathlib import Path
import tempfile
import unittest
from types import SimpleNamespace
from unittest.mock import patch

import analysis as A
import run as R


class Numbers(unittest.TestCase):
    def test_ticks(self):
        self.assertEqual(A.ticks_to_ns(3), 125)
        self.assertEqual(A.ticks_to_ns(24_000_000), 1_000_000_000)

    def test_percentiles(self):
        v = [4, 1, 3, 2]
        self.assertEqual(A.percentile(v, 0), 1)
        self.assertEqual(A.percentile(v, 50), 2.5)
        self.assertEqual(A.percentile(v, 100), 4)
        self.assertAlmostEqual(A.percentile(list(range(1, 101)), 95), 95.05)
        self.assertEqual(A.percentile([7], 99), 7)
        with self.assertRaises(ValueError):
            A.percentile([], 50)

    def test_paired(self):
        r = A.paired([10, 12, 20], [9, 9, 9])
        self.assertEqual(r["values"], [1, 3, 11])
        self.assertEqual(r["median"], 3)  # median of differences, not difference of medians
        self.assertEqual(r["range"], [1, 11])
        lo, hi = r["interval_rough"]
        self.assertTrue(1 <= lo <= 3 <= hi <= 11)
        self.assertEqual(A.paired([10, 12, 20], [9, 9, 9]), r)  # seeded
        with self.assertRaises(ValueError):
            A.paired([1], [1, 2])
        self.assertIsNone(A.paired([2], [1])["interval_rough"])  # one pair has no interval


class Rule(unittest.TestCase):
    P = 1000 / 120

    def verdict(self, cpu=0.0, copy=0.0, late=0.0, misses=False):
        return A.classify(cpu, copy, self.P, late, misses)

    def test_edges(self):
        self.assertEqual(self.verdict(0.0999, 0.0999 * self.P, 0.0999), "unimportant")
        self.assertEqual(self.verdict(cpu=0.10), "modest")
        self.assertEqual(self.verdict(copy=0.10 * self.P), "modest")
        self.assertEqual(self.verdict(late=0.1), "modest")
        self.assertEqual(self.verdict(cpu=0.2499), "modest")
        self.assertEqual(self.verdict(cpu=0.25), "important")
        self.assertEqual(self.verdict(late=0.999), "modest")
        self.assertEqual(self.verdict(late=1.0), "important")
        self.assertEqual(self.verdict(misses=True), "important")
        self.assertEqual(self.verdict(cpu=-0.01, late=-2), "unimportant")

    def test_gate(self):
        self.assertTrue(A.gate(8.0, 120 * 0.995, 120)["pass"])
        self.assertFalse(A.gate(1000 / 120, 120, 120)["pass"])  # p95 must be below the period
        self.assertFalse(A.gate(8.0, 120 * 0.9949, 120)["pass"])

    def test_pilot_stop(self):
        u, m = {"verdict": "unimportant"}, {"verdict": "modest"}
        self.assertTrue(A.pilot_stops([u, u]))
        self.assertFalse(A.pilot_stops([u]))
        self.assertFalse(A.pilot_stops([u, m]))
        self.assertFalse(A.pilot_stops([]))

    def runs(self, cores, late=0.0, fps=60.0, copy=1.0):
        return [{"player": {"cpu_cores": c}, "late_fraction": late, "achieved_fps": fps,
                 "copy_stage_p95_ms": copy, "service": None} for c in cores]

    def test_compare(self):
        x = self.runs([0.10] * 5)
        r = A.compare(x, self.runs([0.40] * 5, fps=50), 60)
        self.assertTrue(r["f_misses_rate_x_holds"])
        self.assertEqual(r["verdict"], "important")
        r = A.compare(x, self.runs([0.15] * 5), 60)
        self.assertEqual((r["verdict"], r["ambiguous"]), ("unimportant", False))
        r = A.compare(x, self.runs([0.18, 0.19, 0.20, 0.21, 0.22]), 60)
        self.assertTrue(r["ambiguous"])  # straddles the 0.10-core threshold
        self.assertEqual(A.compare(self.runs([0.1]), self.runs([0.4]), 60)["verdict"], "important")  # n=1
        r = A.compare(self.runs([0.1] * 3, fps=50), self.runs([0.1] * 3, fps=50), 60)
        self.assertFalse(r["f_misses_rate_x_holds"])  # X did not hold it either


class Runs(unittest.TestCase):
    def usage(self, at, ticks, instructions):
        one = lambda pid, t, i: {"pid": pid, "start_abstime": 1, "user_ticks": t, "system_ticks": 0,
                                 "instructions": i, "cycles": 0, "energy_nj": 0}
        return {"at_ns": at, "player": one(1, ticks, instructions),
                "vt_services": [one(2, ticks, instructions), one(3, 5, 5)]}

    def run_file(self):
        names = [f"{s}_{k}" for s in A.STAGES for k in ("wall", "cpu")]
        columns = names + ["present_late_ns", "backlog", "release_late_ns", "unit_bytes"]
        rows = []
        for late in (1, 20_000_000):
            row = [0] * len(columns)
            for name, value in (("download_wall", 2e6), ("export_wall", 3e6), ("update_wall", 1e6),
                                ("present_late_ns", late), ("unit_bytes", 100)):
                row[columns.index(name)] = value
            rows.append(row)
        return {"variant": "F", "mode": [2560, 1440, 60], "frames": 2, "elapsed_ns": 33_333_333,
                "columns": columns, "rows": rows, "units": 2, "decoded": 2, "submitted": 2,
                "leases": {"acquired": 2, "released": 2}, "timebase": [125, 3],
                "usage_start": self.usage(0, 0, 0), "usage_end": self.usage(1_000_000_000, 6_000_000, 100),
                "images": ["/fw/libSDL3.dylib", "/usr/lib/libSystem.B.dylib",
                           "/opt/homebrew/lib/libfreetype.6.dylib"],
                "details": {"frame_bytes": 10, "period_ns": 16_666_666, "hardware_frames": 2,
                            "uploads": 2, "geometry_changes": 0, "hidden_frames": 0, "renderer": "metal", "output_size": [3440, 1440],
                            "destination": [440, 0, 2560, 1440],
                            "display": {"width": 3440, "height": 1440, "refresh": 165},
                            "window_flags_start": 0x205, "window_flags_end": 0x205}}

    EXPECT = {"frameworks": "/fw", "display": (3440, 1440, 165)}

    def test_metrics(self):
        m = A.run_metrics(self.run_file())
        self.assertAlmostEqual(m["player"]["cpu_cores"], 0.25)  # 6e6 ticks = 250 ms in 1 s
        self.assertAlmostEqual(m["service"]["cpu_cores"], 0.25)
        self.assertEqual(m["late_fraction"], 0.5)
        self.assertAlmostEqual(m["copy_stage_p95_ms"], 6.0)

    def test_ambiguous_service(self):
        run = self.run_file()
        run["usage_end"]["vt_services"][1]["instructions"] = 90
        self.assertIsNone(A.run_metrics(run)["service"])

    def test_validity(self):
        self.assertEqual(A.check_run(self.run_file(), self.EXPECT), [])
        for change in (
            lambda r: r["details"].update(renderer="software"),
            lambda r: r["details"].update(hardware_frames=1),
            lambda r: r["details"].update(uploads=0),
            lambda r: r["details"].update(output_size=[2560, 1440]),
            lambda r: r["details"].update(window_flags_end=0x8),
            lambda r: r.update(submitted=1),
            lambda r: r["leases"].update(released=1),
            lambda r: r["images"].append("/opt/homebrew/lib/libSDL3.0.dylib"),
            lambda r: r["images"].append("/opt/homebrew/lib/libavcodec.63.dylib"),
        ):
            run = self.run_file()
            change(run)
            self.assertTrue(A.check_run(run, self.EXPECT))


class DirectRuns(unittest.TestCase):
    run_file = Runs.run_file
    usage = Runs.usage
    EXPECT = Runs.EXPECT
    def metal_file(self):
        run = self.run_file()
        run.update(variant="M", profile="hevc", timers=1)
        run["columns"] += ["import_wall", "import_cpu"]
        for i, row in enumerate(run["rows"]):
            for name in ("download_wall", "export_wall", "update_wall"):
                row[run["columns"].index(name)] = 0
            for name, value in (("draw_wall", i * 4_000_000), ("present_wall", (1 - i) * 4_000_000)):
                row[run["columns"].index(name)] = value
            row.extend((200_000, 100_000))
        run["details"].update(uploads=0, metal_direct="required", direct={
            "imports": 2, "draws": 2, "no_pass": 0, "import_failed": 0, "cap_timeouts": 0,
            "owners_created": 2, "owners_destroyed": 1, "peak_live": 3, "live_after_drain": 0,
            "drain_ms": 2.5, "pixel_format": "420v", "filter": "nearest",
            "session": {"imported": 3, "drawn": 3, "no_pass": 0, "import_failed": 0,
                        "cap_timeouts": 0, "owners_created": 3, "owners_destroyed": 3, "peak_live": 3},
        })
        return json.loads(json.dumps(run))

    def test_import_and_per_frame_render_sum(self):
        run = self.metal_file()
        self.assertEqual(A.check_run(run, self.EXPECT), [])
        metrics = A.run_metrics(run)
        self.assertEqual(metrics["import_p95_ms"], 0.2)
        self.assertNotIn("copy_stage_p95_ms", metrics)
        self.assertEqual(metrics["stages_ms"]["draw_present_wall"]["p95"], 4.0)
        self.assertEqual(metrics["late_fraction"], 0.5)

    def test_direct_gates(self):
        for key in ("imports", "draws", "no_pass", "import_failed", "cap_timeouts", "live_after_drain",
                    "peak_live", "pixel_format", "filter"):
            with self.subTest(key=key):
                run = self.metal_file()
                run["details"]["direct"][key] = 5
                self.assertTrue(A.check_run(run, self.EXPECT))
        for key in ("owners_created", "owners_destroyed", "no_pass", "import_failed", "cap_timeouts",
                    "peak_live"):
            with self.subTest(session_key=key):
                run = self.metal_file()
                run["details"]["direct"]["session"][key] = 8
                self.assertTrue(A.check_run(run, self.EXPECT))
        for name in ("download", "export", "update"):
            for kind in ("wall", "cpu"):
                with self.subTest(stage=name, clock=kind):
                    run = self.metal_file()
                    run["rows"][-1][run["columns"].index(f"{name}_{kind}")] = 1
                    self.assertTrue(A.check_run(run, self.EXPECT))
        for key, value in (("hardware_frames", 1), ("uploads", 1), ("geometry_changes", 1), ("hidden_frames", 1), ("renderer", "software"),
                           ("metal_direct", "off"), ("destination", [0, 0, 2560, 1440]),
                           ("output_size", [2560, 1440]), ("display", {"width": 1, "height": 1, "refresh": 1}),
                           ("window_flags_start", 8), ("window_flags_end", 64)):
            with self.subTest(detail=key):
                run = self.metal_file()
                run["details"][key] = value
                self.assertTrue(A.check_run(run, self.EXPECT))
        for key, value in (("decoded", 1), ("units", 1), ("submitted", 1), ("profile", "hevc10"),
                           ("leases", {"acquired": 2, "released": 1}), ("timers", 0)):
            with self.subTest(key=key):
                run = self.metal_file()
                run[key] = value
                self.assertTrue(A.check_run(run, self.EXPECT))
        run = self.metal_file()
        run["rows"][0].pop()
        self.assertTrue(A.check_run(run, self.EXPECT))
        run = self.metal_file()
        run["details"]["direct"] = None
        self.assertTrue(A.check_run(run, self.EXPECT))

    def block(self, name, x, f, m):
        runs = {}
        for variant, ticks in (("X", x), ("F", f), ("M", m)):
            raw = self.metal_file() if variant == "M" else self.run_file()
            raw.update(variant=variant)
            raw["usage_end"]["player"]["user_ticks"] = ticks
            if variant == "F":
                raw["elapsed_ns"] = 40_000_000
                raw["rows"][1][raw["columns"].index("present_late_ns")] = 0
            metrics = A.run_metrics(raw)
            metrics["window"] = {key: raw["details"][key] for key in A.MATCHED_WINDOW_FIELDS}
            runs[f"{variant}-1440p60"] = metrics
        return {"name": name, "status": "complete", "order": list(reversed(runs)), "runs": runs}

    def test_metal_pairs(self):
        blocks = [self.block("block1", 0, 24_000_000, 6_000_000),
                  self.block("block2", 24_000_000, 12_000_000, 18_000_000)]
        result = A.compare_metal(blocks, "1440p60")
        self.assertEqual(result["F-M"]["cpu_cores"]["values"], [0.75, -0.25])
        self.assertEqual(result["M-X"]["cpu_cores"]["values"], [0.25, -0.25])
        self.assertEqual(result["F-M"]["cpu_cores"]["median"], 0.25)
        self.assertEqual(result["F-M"]["cpu_cores"]["range"], [-0.25, 0.75])
        self.assertEqual(result["F-M"]["cpu_cores"]["interval_rough"], [-0.25, 0.75])
        self.assertEqual(result["F-M"]["late_points"]["values"], [-50, -50])
        self.assertEqual(result["F-M"]["fps"]["n"], 2)
        self.assertAlmostEqual(result["F-M"]["fps"]["median"], -10, places=5)
        self.assertEqual(result["F-M"]["draw_present_wall_p95_ms"]["median"], -4)
        self.assertEqual(result["M-X"]["draw_present_wall_p95_ms"]["median"], 4)
        self.assertIn("Whole renderer change", result["F-M"]["description"])
        self.assertNotIn("draw_wall_p95_ms", result["F-M"])
        self.assertNotIn("present_wall_p95_ms", result["F-M"])

    def test_reject_incomplete_mismatched_and_reused_blocks(self):
        block = self.block("block1", 1, 2, 3)
        for bad_status in ("invalid", "in progress"):
            with self.assertRaises(ValueError):
                A.compare_metal([dict(block, status=bad_status)], "1440p60")
        with self.assertRaises(ValueError):
            A.compare_metal([block, block], "1440p60")
        for missing in block["runs"]:
            partial = copy.deepcopy(block)
            del partial["runs"][missing]
            with self.assertRaises(ValueError):
                A.compare_metal([partial], "1440p60")
        for field in A.MATCHED_WINDOW_FIELDS:
            for variant in ("F", "M"):
                unmatched = copy.deepcopy(block)
                unmatched["runs"][f"{variant}-1440p60"]["window"][field] = None
                with self.subTest(field=field, variant=variant), self.assertRaises(ValueError):
                    A.compare_metal([unmatched], "1440p60")


class Runner(unittest.TestCase):
    def bench(self, root):
        bench = R.Bench(SimpleNamespace(dry_run=True, variants=list(A.PACED),
                                        bg_limit=5, results=root, clips=["4k60"]))
        bench.seed = 1
        self.addCleanup(bench.close)
        return bench

    def test_preserves_failed_attempt_before_resume(self):
        with tempfile.TemporaryDirectory() as root:
            bench = self.bench(root)
            specs = bench.paced_specs(["4k60"])
            source = DirectRuns().block("fixture", 1, 2, 3)["runs"]
            fixture = {v: source[f"{v}-1440p60"] for v in A.PACED}

            def run_spec(spec, out):
                out.write_text(json.dumps(spec))
                if fail and spec["variant"] == "M":
                    raise R.Stop("import_failed was nonzero")
                return dict(fixture[spec["variant"]], other_load_cores_approx=0)

            with patch.object(bench, "run_spec", side_effect=run_spec), patch.object(R, "thermal_state", return_value=0), patch.object(R, "busy_percent", return_value=0):
                fail = True
                with self.assertRaisesRegex(R.Stop, "import_failed"):
                    bench.block("pilot", "block1", specs)
                self.assertFalse((Path(root) / "pilot/block1/block.json").exists())
                self.assertTrue((Path(root) / "pilot/block1/attempt-1/M-4k60.json").exists())
                self.assertEqual(R.invalid_attempts(Path(root))[0]["reason"], "import_failed was nonzero")
                fail = False
                finished = bench.block("pilot", "block1", specs)
                self.assertEqual(finished["attempt"], 2)
                self.assertEqual(finished["status"], "complete")
                self.assertEqual(set(finished["runs"]), {"X-4k60", "F-4k60", "M-4k60"})
                self.assertEqual(len(R.invalid_attempts(Path(root))), 1)

    def test_m_timer_overhead_requires_shared_passing_level(self):
        with tempfile.TemporaryDirectory() as root:
            bench = self.bench(root)
            bench.dry = False
            bench.s.timer_pairs = 3

            reduced_overhead = False

            def block(phase, name, specs, shuffle):
                return {"runs": {s["id"]: {"player": {"cpu_s": (
                    1.03 if s["variant"] == "M" and (s["timers"] == "on"
                                                     or reduced_overhead and s["timers"] == "reduced") else 1
                )}} for s in specs}}

            with patch.object(bench, "block", side_effect=block) as mock:
                history = bench.timer_check()
                self.assertEqual([e["pass"] for e in history], [True, False, True, True])
                self.assertEqual(bench.timers, "reduced")
                pairs = [call.args[2] for call in mock.call_args_list if call.args[1].startswith("M-on")]
                self.assertEqual([[s["timers"] for s in p] for p in pairs],
                                 [["on", "off"], ["off", "on"], ["on", "off"]])
            reduced_overhead = True
            with patch.object(bench, "block", side_effect=block):
                with self.assertRaisesRegex(R.Stop, "even when reduced"):
                    bench.timer_check()



if __name__ == "__main__":
    unittest.main()

"""Stricter coverage for the inherited M6 regression exceptions and queue simulator."""
import csv
import difflib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile


def regressions(binary):
    result = subprocess.run([binary], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    print(result.stdout, end="")
    result.check_returncode()
    # M6 whitelists scenario prefixes. Pin the specific cases and measured
    # costs too, so a degraded result under the same prefix cannot pass.
    reference = Path(__file__).with_name("m6-known.txt").read_text().splitlines()
    observed = sorted(line for line in result.stdout.splitlines() if line.startswith("KNOWN ["))
    if reference != observed:
        mismatch = difflib.unified_diff(reference, observed, "M6 known cases", "observed", lineterm="")
        raise SystemExit("Review the changed regression results\n" + "\n".join(mismatch))
    print(f"Verified {len(observed)} individual inherited exceptions including event counts.")


def queues(binary):
    columns = ("arrival_sequence frame rtp_timestamp rtp_valid decode_complete_us pacer_arrival_us "
               "display_refresh_hz stream_rate_hz session_latency_mode prepare_us present_call_us "
               "controller_call_us can_latch_present").split()
    with tempfile.TemporaryDirectory() as d:
        fixture = Path(d) / "arrivals.csv"
        for overload, latch in [(False, True), (True, True), (True, False)]:
            rows = []
            for i in range(1, 1201):
                arrival = 1000000 + i * 10000
                work = 35000 if overload and 350 <= i < 370 else 200
                rows.append([i, i, (0xffff0000 + i * 900) & 0xffffffff, 1, arrival - 100,
                             arrival, 120, 100, 1, work, 100, 5, int(latch)])
            with fixture.open("w", newline="") as f:
                writer = csv.writer(f)
                writer.writerow(columns)
                writer.writerows(rows)
            command = [binary, str(fixture), "--queue-capacity", "3"]
            run = json.loads(subprocess.check_output(command))["scenarios"][0]
            if (not run["accounting_valid"] or run["arrivals"] != len(rows)
                    or run["presented"] + run["total_drops"] != len(rows)
                    or not (0 < run["maximum_queue_depth"] <= 3)
                    or run["can_latch_present"] != latch
                    or bool(run["total_drops"]) != overload
                    or run["adaptive_spacing_violations"]):
                raise SystemExit(f"Unexpected queue result {run}")
            print(f"latch={latch}, overload={overload}, shown={run['presented']}, "
                  f"drops={run['total_drops']}, depth={run['maximum_queue_depth']}")
        with fixture.open("a", newline="") as f:
            csv.writer(f).writerow(rows[-1])
        duplicate = subprocess.run(command, capture_output=True, text=True,
                                   env={**os.environ, "QT_FORCE_STDERR_LOGGING": "1"})
        if duplicate.returncode != 1 or "duplicated" not in duplicate.stderr:
            raise SystemExit("The queue simulator must reject duplicate arrival identities")


if __name__ == "__main__":
    {"regressions": regressions, "queues": queues}[sys.argv[1]](sys.argv[2])

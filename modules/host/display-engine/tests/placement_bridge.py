"""Identity and eligibility tests for the provider's session-local KWin bridge."""
import ast
from contextlib import redirect_stdout
import io
import os
from pathlib import Path
import subprocess
import sys
import unittest
import time

source = Path(__file__).parents[1].joinpath('src/linux/placement_bridge.py').read_text()
tree = ast.parse(source)
functions = [node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name in ('identity', 'steam_matches')]
bridge = next(node for node in tree.body if isinstance(node, ast.ClassDef) and node.name == 'Bridge')
methods = [node for node in bridge.body if isinstance(node, ast.FunctionDef) and node.name in ('ArmReady', 'Offer', 'Result', 'owned', 'resolve', 'scan')]
for method in methods: method.decorator_list = []
module = ast.Module(body=functions + methods, type_ignores=[])
class ImmediateGLib:
    @staticmethod
    def timeout_add(_delay, callback): callback()

namespace = {'os': os, 'time': time, 'GLib': ImmediateGLib, 'uid': os.getuid()}
exec(compile(module, '<placement bridge>', 'exec'), namespace)

class PlacementIdentity(unittest.TestCase):
    def setUp(self):
        self.original_identity = namespace['identity']
        self.original_steam = namespace['steam_matches']

    def tearDown(self):
        namespace['identity'] = self.original_identity
        namespace['steam_matches'] = self.original_steam

    def test_real_process_identity_and_missing_process(self):
        identity = namespace['identity']
        self.assertGreater(identity(os.getpid())[1], 0)
        self.assertIsNone(identity(2 ** 30))

    def test_exact_numeric_steam_environment(self):
        child = subprocess.Popen([sys.executable, '-u', '-c', 'import time; print("ready"); time.sleep(5)'], stdout=subprocess.PIPE, env={**os.environ, 'SteamAppId': '4312'})
        try:
            self.assertEqual(child.stdout.readline(), b'ready\n')
            self.assertTrue(namespace['steam_matches'](child.pid, b'4312'))
            self.assertFalse(namespace['steam_matches'](child.pid, b'431'))
            self.assertFalse(namespace['steam_matches'](child.pid, None))
        finally:
            child.terminate()
            child.wait()
            child.stdout.close()

    def test_offer_between_arm_and_pid_arrival_is_buffered_and_reverified(self):
        class State:
            def trusted(self, sender): return sender == 'kwin'
            def resolve(self): namespace['resolve'](self)
            def owned(self, pid, ident): return namespace['owned'](self, pid, ident)
        state = State()
        state.watch = False
        state.armed = False
        state.pending = []
        state.offered = {}
        state.track_descendants = True
        state.seen = {}
        state.steam = None
        state.group = None
        namespace['identity'] = lambda pid: (1, 22, 1) if pid == 101 else None
        namespace['steam_matches'] = lambda pid, steam: False
        prelaunch = []
        namespace['Offer'](state, 'prep-window', '101', prelaunch.append, None, 'kwin')
        self.assertEqual(prelaunch, [False])
        state.armed = True
        early = []
        namespace['Offer'](state, 'new-window', '101', early.append, None, 'kwin')
        self.assertEqual(early, [])
        self.assertEqual(len(state.pending), 1)
        state.seen = {101: 22}
        state.watch = True
        namespace['resolve'](state)
        self.assertEqual(early, [True])
        self.assertEqual(state.offered, {('new-window', 101): 22})
        # A buffered event cannot become eligible after its short lifetime.
        expired = []
        state.pending = [('expired', 101, 22, time.monotonic() - 3, expired.append)]
        namespace['resolve'](state)
        self.assertEqual(expired, [False])
        self.assertNotIn(('expired', 101), state.offered)

    def test_reparented_child_requires_live_original_group_sentinel(self):
        class State:
            track_descendants = True
            seen = {}
            steam = None
            offered = {}
            def owned(self, pid, ident): return namespace['owned'](self, pid, ident)
        anchor = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'], process_group=0)
        launcher = None
        child_pid = None
        try:
            anchor_identity = namespace['identity'](anchor.pid)
            self.assertEqual(anchor_identity[2], anchor.pid)
            launcher = subprocess.Popen([sys.executable, '-u', '-c',
                'import os,time; p=os.fork(); '
                'print(p, flush=True) if p else time.sleep(30)'],
                stdout=subprocess.PIPE, process_group=anchor.pid)
            child_pid = int(launcher.stdout.readline())
            launcher.wait(timeout=5)
            child = namespace['identity'](child_pid)
            self.assertIsNotNone(child)
            self.assertNotEqual(child[0], launcher.pid)
            self.assertEqual(child[2], anchor.pid)
            state = State()
            state.group = (anchor.pid, anchor_identity[1])
            self.assertTrue(state.owned(child_pid, child))
            state.watch = True
            result = []
            state.pending = [('reparented', child_pid, child[1], time.monotonic(), result.append)]
            namespace['resolve'](state)
            self.assertEqual(result, [True])
            self.assertEqual(state.offered[('reparented', child_pid)], child[1])
            self.assertFalse(state.owned(os.getpid(), namespace['identity'](os.getpid())))
            state.group = (anchor.pid, anchor_identity[1] + 1)
            self.assertFalse(state.owned(child_pid, child))
            self.assertFalse(state.owned(anchor.pid, anchor_identity))
        finally:
            if child_pid:
                try: os.kill(child_pid, 9)
                except ProcessLookupError: pass
            if launcher and launcher.stdout: launcher.stdout.close()
            anchor.terminate()
            anchor.wait(timeout=5)

    def test_wait_for_launch_identity_starts_only_after_arm_barrier(self):
        # A launch may spend over 120 seconds in preparation before arming.
        # No watchdog for that interval may be registered at module startup.
        for node in tree.body:
            if node is bridge:
                continue
            for call in ast.walk(node):
                if isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute):
                    self.assertFalse(call.func.attr == 'timeout_add_seconds' and
                        call.args and isinstance(call.args[0], ast.Constant) and call.args[0].value == 120)
        timers = []
        class Clock:
            @staticmethod
            def timeout_add_seconds(delay, callback): timers.append((delay, callback))
        class Loop:
            stopped = False
            def quit(self): self.stopped = True
        class State:
            arming = True
            armed = False
            watch = False
            def trusted(self, sender): return sender == 'kwin'
        previous_glib = namespace['GLib']
        namespace['GLib'] = Clock
        namespace['loop'] = Loop()
        try:
            state = State()
            self.assertEqual(timers, [])  # even after simulated long preparation
            namespace['ArmReady'](state, 'kwin')
            self.assertTrue(state.armed)
            self.assertEqual([timer[0] for timer in timers], [120])
            state.watch = True
            timers[0][1]()
            self.assertFalse(namespace['loop'].stopped)
            state.watch = False
            timers[0][1]()
            self.assertTrue(namespace['loop'].stopped)
        finally:
            namespace['GLib'] = previous_glib
            del namespace['loop']

    def test_overlap_report_requires_verified_offer_and_is_not_a_move(self):
        class State:
            placed = False
            offered = {('window', 101): 22, ('reused', 102): 1, ('moved', 103): 3}
            def trusted(self, sender): return sender == 'kwin'
        state = State()
        namespace['identity'] = lambda pid: {101:(1,22,1), 102:(1,2,1), 103:(1,3,1)}.get(pid)
        output = io.StringIO()
        with redirect_stdout(output):
            namespace['Result'](state, 'window', '101', 'overlap', 'not-kwin')
            namespace['Result'](state, 'never-offered', '101', 'overlap', 'kwin')
            namespace['Result'](state, 'reused', '102', 'overlap', 'kwin')
            namespace['Result'](state, 'window', '101', 'overlap', 'kwin')
        self.assertEqual(output.getvalue(), 'OVERLAP\n')
        self.assertFalse(state.placed)
        with redirect_stdout(output):
            namespace['Result'](state, 'moved', '103', 'true', 'kwin')
        self.assertTrue(state.placed)
        self.assertEqual(output.getvalue(), 'OVERLAP\nMOVED moved\n')

    def test_steam_only_does_not_scan_proc(self):
        class State:
            watch = True
            track_descendants = False
            def resolve(self): self.resolved = True
        state = State()
        original = os.listdir
        try:
            os.listdir = lambda path: self.fail('Steam-only watcher scanned /proc')
            self.assertTrue(namespace['scan'](state))
            self.assertTrue(state.resolved)
        finally:
            os.listdir = original

    def test_only_live_tracked_generation_or_explicit_steam_id_is_allowed(self):
        class Bridge:
            def owned(self, pid, ident): return namespace['owned'](self, pid, ident)
        state = Bridge()
        state.watch = True
        state.track_descendants = True
        state.seen = {101: 22}
        state.steam = b'4312'
        state.group = None
        state.offered = {}
        results = []
        state.pending = [('owned', 101, 22, time.monotonic(), results.append), ('reused', 102, 1, time.monotonic(), results.append), ('steam', 103, 9, time.monotonic(), results.append), ('unrelated', 104, 8, time.monotonic(), results.append)]
        namespace['identity'] = lambda pid: {101:(1,22,1), 102:(1,2,1), 103:(1,9,1), 104:(1,8,1)}.get(pid)
        namespace['steam_matches'] = lambda pid, steam: pid == 103 and steam == b'4312'
        namespace['resolve'](state)
        self.assertEqual(results, [True, False, True])
        self.assertEqual(set(state.offered), {('owned', 101), ('steam', 103)})
        self.assertEqual([p[0] for p in state.pending], ['unrelated'])
        # External launchers never match a launcher descendant.
        state.track_descendants = False
        state.pending = [('launcher', 101, 22, time.monotonic(), results.append)]
        namespace['resolve'](state)
        self.assertNotIn(('launcher', 101), state.offered)

if __name__ == '__main__': unittest.main()

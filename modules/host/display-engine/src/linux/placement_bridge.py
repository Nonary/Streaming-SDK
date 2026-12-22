# Session-local KWin bridge. Started by the display provider, not installed as a service.
import dbus
import dbus.service
import dbus.mainloop.glib
from gi.repository import GLib
import json
import os
import secrets
import sys
import tempfile
import time

BUS = 'org.vibeshine.Placement.p' + secrets.token_hex(16)
PATH = '/org/vibeshine/Placement'
IFACE = 'org.vibeshine.Placement'
connector = sys.argv[1]
uid = os.getuid()
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
bus = dbus.SessionBus()
kwin = bus.get_name_owner('org.kde.KWin')
name = dbus.service.BusName(BUS, bus, do_not_queue=True)
loop = GLib.MainLoop()

# The only window source is windowAdded after the script's baseline. It does
# not scan or manipulate existing windows, even when a Steam identity matches.
script = r'''
const service = SERVICE;
const outputName = OUTPUT;
function target() {
    const matches = workspace.screens.filter(o => o.name === outputName);
    return matches.length === 1 ? matches[0] : null;
}
function offer(w) {
    if (!w.normalWindow || !w.moveableAcrossScreens || !w.pid) return;
    const id = String(w.internalId), pid = String(w.pid);
    callDBus(service, '/org/vibeshine/Placement', 'org.vibeshine.Placement', 'Offer', id, pid, function(ok) {
        if (!ok || w.deleted || String(w.internalId) !== id || String(w.pid) !== pid || !w.normalWindow || !w.moveableAcrossScreens) return;
        const out = target();
        if (!out) return;
        if (w.output !== out) workspace.sendClientToScreen(w, out);
        callDBus(service, '/org/vibeshine/Placement', 'org.vibeshine.Placement', 'Verify', id, pid, function(valid) {
            const now = target();
            const still = !w.deleted && String(w.internalId) === id && String(w.pid) === pid;
            let result = 'false';
            if (valid && still && now !== null) {
                if (w.output === now) {
                    result = 'true';
                } else if (w.output && w.output.geometry && now.geometry) {
                    // A move can leave the window on its original output when
                    // both logical outputs start at the same desktop position.
                    const actual = w.output.geometry, selected = now.geometry;
                    if (Number.isFinite(actual.x) && Number.isFinite(actual.y) &&
                        actual.x === selected.x && actual.y === selected.y) result = 'overlap';
                }
            }
            callDBus(service, '/org/vibeshine/Placement', 'org.vibeshine.Placement', 'Result', id, pid, result);
        });
    });
}
workspace.windowAdded.connect(offer);
callDBus(service, '/org/vibeshine/Placement', 'org.vibeshine.Placement', 'Ready', String(target() !== null));
'''.replace('SERVICE', json.dumps(BUS)).replace('OUTPUT', json.dumps('Virtual-' + connector))


def identity(pid):
    try:
        p = '/proc/' + str(pid)
        if os.stat(p).st_uid != uid:
            return None
        with open(p + '/stat') as stat_file:
            data = stat_file.read()
        fields = data[data.rfind(')') + 2:].split()
        return (int(fields[1]), int(fields[19]), int(fields[2]))  # parent, start ticks, process group
    except (OSError, ValueError, IndexError):
        return None


def steam_matches(pid, app):
    if not app:
        return False
    try:
        with open('/proc/' + str(pid) + '/environ', 'rb') as environ:
            entries = environ.read(1024 * 1024).split(b'\0')
        return any(e in (b'SteamAppId=' + app, b'SteamGameId=' + app) for e in entries)
    except OSError:
        return False


class Bridge(dbus.service.Object):
    def __init__(self):
        super().__init__(name, PATH)
        self.watch = False
        self.armed = False
        self.arming = False
        self.track_descendants = False
        self.steam = None
        self.group = None
        self.seen = {}
        self.pending = []
        self.offered = {}
        self.placed = False

    def trusted(self, sender):
        return sender == kwin and bus.get_name_owner('org.kde.KWin') == kwin

    @dbus.service.method(IFACE, in_signature='s', out_signature='', sender_keyword='sender')
    def Ready(self, available, sender=None):
        if self.trusted(sender):
            print('READY' if available == 'true' else 'FAILED', flush=True)
            if available != 'true': loop.quit()

    @dbus.service.method(IFACE, in_signature='', out_signature='', sender_keyword='sender')
    def ArmReady(self, sender=None):
        # KWin sends this on the same D-Bus connection as Offer, fencing all
        # events emitted before this script ran in the compositor.
        if self.trusted(sender) and self.arming and not self.armed and not self.watch:
            self.armed = True
            # Preparation can take arbitrarily long before this barrier. Only
            # bound the interval after arming, while waiting for launch identity.
            GLib.timeout_add_seconds(120, lambda: ((loop.quit() if not self.watch else None), False)[1])
            print('ARMED', flush=True)

    @dbus.service.method(IFACE, in_signature='ss', out_signature='b', sender_keyword='sender', async_callbacks=('reply', 'error'))
    def Offer(self, window, pid, reply, error, sender=None):
        if not self.trusted(sender) or not (self.watch or self.armed):
            reply(False); return
        try:
            pid = int(pid)
            ident = identity(pid)
            if not ident or pid <= 0:
                reply(False); return
        except ValueError:
            reply(False); return
        if len(self.pending) >= 256:
            reply(False); return
        self.pending.append((str(window), pid, ident[1], time.monotonic(), reply))
        self.resolve()

    @dbus.service.method(IFACE, in_signature='ss', out_signature='b', sender_keyword='sender')
    def Verify(self, window, pid, sender=None):
        if not self.trusted(sender): return False
        try: pid = int(pid)
        except ValueError: return False
        start = self.offered.get((str(window), pid))
        ident = identity(pid)
        return bool(start is not None and ident and ident[1] == start)

    @dbus.service.method(IFACE, in_signature='sss', out_signature='', sender_keyword='sender')
    def Result(self, window, pid, success, sender=None):
        if not self.trusted(sender): return
        try: pid = int(pid)
        except ValueError: return
        start = self.offered.pop((str(window), pid), None)
        ident = identity(pid)
        if start is not None and ident and ident[1] == start:
            if success == 'true':
                self.placed = True
                print('MOVED ' + str(window), flush=True)
            elif success == 'overlap':
                print('OVERLAP', flush=True)

    def owned(self, pid, ident):
        if not self.track_descendants or not ident:
            return False
        if self.seen.get(pid) == ident[1]:
            return True
        if not self.group:
            return False
        group, start = self.group
        anchor = identity(group)
        return bool(anchor and anchor[1] == start and anchor[2] == group and
                    pid != group and ident[2] == group and ident[1] >= start)

    def resolve(self):
        if not self.watch: return
        pending = self.pending
        self.pending = []
        for window, pid, start, offered_at, reply in pending:
            ident = identity(pid)
            allowed = bool(time.monotonic() - offered_at < 2 and ident and ident[1] == start and (self.owned(pid, ident) or steam_matches(pid, self.steam)))
            if allowed:
                # KWin emits windowAdded before some Wayland clients finish
                # their initial configure. Let that placement settle before
                # moving, then recheck the same process generation.
                def grant(window=window, pid=pid, start=start, reply=reply):
                    current = identity(pid)
                    valid = bool(current and current[1] == start and
                                 (self.owned(pid, current) or
                                  steam_matches(pid, self.steam)))
                    if valid: self.offered[(window, pid)] = start
                    reply(valid)
                    return False
                GLib.timeout_add(400, grant)
            elif ident and ident[1] == start and time.monotonic() - offered_at < 2:
                self.pending.append((window, pid, start, offered_at, reply))
            else:
                reply(False)

    def scan(self):
        if not self.watch:
            pending = self.pending
            self.pending = []
            for item in pending:
                if time.monotonic() - item[3] < 2:
                    self.pending.append(item)
                else:
                    item[4](False)
            return True
        if not self.track_descendants:
            self.resolve()
            return True
        current = {}
        try: entries = os.listdir('/proc')
        except OSError: return True
        for entry in entries:
            if entry.isdigit():
                pid = int(entry)
                info = identity(pid)
                if info: current[pid] = info
        # Repeatedly close the parent graph, retaining only the same live PID
        # generation. This also fences recycled root PIDs.
        self.seen = {p:s for p,s in self.seen.items() if p in current and current[p][1] == s}
        changed = True
        while changed:
            changed = False
            for p, (parent, start, _group) in current.items():
                if p not in self.seen and parent in self.seen:
                    self.seen[p] = start; changed = True
        self.resolve()
        return True

bridge = Bridge()
jsfile = tempfile.NamedTemporaryFile(mode='w', prefix='vibeshine-kwin-', suffix='.js', delete=False)
jsfile.write(script)
jsfile.close()
plugin = 'vibeshine-placement-' + secrets.token_hex(16)
loaded = False
barrier_loaded = False
barrier_path = None
barrier_plugin = plugin + '-arm'
try:
    scripting = dbus.Interface(bus.get_object('org.kde.KWin', '/Scripting'), 'org.kde.kwin.Scripting')
    script_id = int(bus.call_blocking('org.kde.KWin', '/Scripting', 'org.kde.kwin.Scripting', 'loadScript', 'ss', (jsfile.name, plugin), timeout=2))
    if script_id < 0: raise RuntimeError('KWin refused script')
    loaded = True
    bus.call_blocking('org.kde.KWin', '/Scripting/Script' + str(script_id), 'org.kde.kwin.Script', 'run', '', (), timeout=2)
    def input_ready(source, condition):
        if condition & (GLib.IO_HUP | GLib.IO_ERR):
            loop.quit(); return False
        line = sys.stdin.readline()
        if not line: loop.quit(); return False
        try:
            command = json.loads(line)
            if command.get('stop'): loop.quit(); return False
            if command.get('arm') is True:
                if bridge.armed or bridge.watch: raise ValueError()
                global barrier_loaded, barrier_path
                bridge.arming = True
                barrier = tempfile.NamedTemporaryFile(mode='w', prefix='vibeshine-kwin-arm-', suffix='.js', delete=False)
                barrier_path = barrier.name
                barrier.write("callDBus(" + json.dumps(BUS) + ", '/org/vibeshine/Placement', 'org.vibeshine.Placement', 'ArmReady');")
                barrier.close()
                barrier_id = int(bus.call_blocking('org.kde.KWin', '/Scripting', 'org.kde.kwin.Scripting', 'loadScript', 'ss', (barrier_path, barrier_plugin), timeout=2))
                if barrier_id < 0: raise ValueError()
                barrier_loaded = True
                bus.call_blocking('org.kde.KWin', '/Scripting/Script' + str(barrier_id), 'org.kde.kwin.Script', 'run', '', (), timeout=2)
                return True
            if not bridge.armed or bridge.watch: raise ValueError()
            pid = int(command['pid'])
            steam = command.get('steam')
            if steam is not None and (not isinstance(steam, str) or not steam.isascii() or not steam.isdigit()): raise ValueError()
            root = identity(pid)
            track_descendants = command.get('track_descendants') is True
            expected_start = command.get('start')
            if root and root[1] != expected_start: root = None
            group = command.get('group')
            if track_descendants:
                if (not isinstance(group, list) or len(group) != 2 or
                    any(type(value) is not int or value <= 0 for value in group)):
                    raise ValueError()
                anchor = identity(group[0])
                if not anchor or anchor[1] != group[1] or anchor[2] != group[0]: raise ValueError()
                bridge.group = tuple(group)
                if root and root[2] != group[0]: raise ValueError()
            elif not root and not steam:
                raise ValueError()
            # Only offers received after the explicit pre-spawn arm may be
            # considered, and each still needs the verified launch identity.
            bridge.watch = True
            GLib.timeout_add_seconds(20, lambda: (print('WAITING', flush=True) if not bridge.placed else None, False)[1])
            bridge.track_descendants = track_descendants
            if root: bridge.seen[pid] = root[1]
            bridge.steam = steam.encode('ascii') if steam else None
            bridge.scan()
        except (ValueError, KeyError, TypeError):
            print('FAILED', flush=True); loop.quit(); return False
        return True
    GLib.io_add_watch(sys.stdin, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, input_ready)
    GLib.timeout_add(250, bridge.scan)
    loop.run()
finally:
    if barrier_loaded:
        try: scripting.unloadScript(barrier_plugin, timeout=2)
        except dbus.DBusException: pass
    if barrier_path:
        try: os.unlink(barrier_path)
        except OSError: pass
    if loaded:
        try: scripting.unloadScript(plugin, timeout=2)
        except dbus.DBusException: pass
    try: os.unlink(jsfile.name)
    except OSError: pass

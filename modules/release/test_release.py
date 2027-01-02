"""Exercise the production publisher without credentials or network access."""
from datetime import datetime, timezone
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from cryptography.exceptions import InvalidSignature
from cryptography.hazmat.primitives import serialization

import build
import check_beta
import release as r


class Workflow(unittest.TestCase):
    def test_host_windows_builds_native_modules_for_both_toolchains(self):
        expected = {'host.input.pointer', 'host.input.desktop', 'host.input.controller', 'host.video.capture'}
        with patch.object(build, 'cargo_example', side_effect=lambda target, *args, **kwargs: target):
            entries = list(build.host(build.WINDOWS, None))
            self.assertEqual(len(entries), 8)
            for target in (build.WINDOWS, build.MINGW):
                self.assertEqual({name for name, platform, source in entries if source == platform == target}, expected)


    def test_host_mingw_linker_omits_private_symbols_and_timestamps(self):
        observation = ('{"reason":"compiler-artifact","target":{"name":"fixture"},'
                       '"filenames":["fixture.dll"],"executable":null}')
        with patch.object(build.subprocess, 'check_output', return_value=observation) as command:
            for target in (build.MINGW, build.WINDOWS):
                with self.subTest(target=target):
                    dll = build.cargo_example(target, 'host-example', 'fixture')
                    self.assertEqual(dll, Path("fixture.dll"))
                    key = 'CARGO_TARGET_' + target.upper().replace('-', '_') + '_RUSTFLAGS'
                    flags = command.call_args.kwargs['env'][key].split()
                    if target == build.MINGW:
                        self.assertIn('strip=symbols', flags)
                        self.assertIn('link-arg=-Wl,--no-insert-timestamp', flags)
                    else:
                        self.assertEqual(flags, ['-C', 'link-arg=/Brepro'])

    def test_linux_seat_requires_a_working_contract(self):
        with patch.object(build, "cargo_example", return_value=Path("worker")), \
                patch.object(build.subprocess, "check_output", return_value=b"unavailable"):
            with self.assertRaisesRegex(ValueError, "contract"):
                list(build.host_seat(build.LINUX, None))

    def test_build_arguments(self):
        for app, role, target in [('Tsuki', 'client', build.MAC[0]),
                                  ('Amaterasu', 'host', build.WINDOWS),
                                  ('client', 'client', build.LINUX), ('host', 'host', build.LINUX)]:
            with self.subTest(app=app), tempfile.TemporaryDirectory() as output, \
                    patch('sys.argv', ['build.py', app, output]), patch.dict(build.os.environ), \
                    patch.object(build.subprocess, 'check_output', return_value='host: ' + target), \
                    patch.object(build, role, return_value=[]) as builder:
                build.main()
                builder.assert_called_once()
                self.assertEqual(builder.call_args.args[0], target)


class Publisher(unittest.TestCase):
    repo = 'owner/app-Modules'
    sha = 'a' * 40
    now = 1800000000

    def setUp(self):
        self.keys = {name: r.Ed25519PrivateKey.generate() for name in r.NAMES}
        self.pins = dict(repository=self.repo, keys={k: v.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()
            for k, v in self.keys.items()}, modules=[
                dict(id='host.input.devices', contract='map/1', targets=['any'])])
        self.releases = {}
        self.assets = {}
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.directory = Path(tmp.name)
        self.payload = self.directory / 'host.input.devices--any.bin'
        self.payload.write_bytes(b'[123]')
        mock = patch.object(r, 'gh', self.upload)
        mock.start()
        self.addCleanup(mock.stop)

    def api(self, path, method='GET', **obj):
        if method == 'PATCH':
            return
        self.assertEqual((path, method), ('releases', 'POST'))
        self.assertEqual(obj['target_commitish'], 'main')
        tag = obj['tag_name']
        self.assets[tag] = {}
        self.releases[tag] = dict(id=tag, draft=False, **obj)
        return self.releases[tag]

    def pages(self, path):
        if path == 'releases':
            return self.releases.values()
        return self.assets[path.split('/')[1]].values()

    def read(self, asset):
        return asset['data']

    def upload(self, command, operation, tag, file, *args):
        self.assertEqual((command, operation), ('release', 'upload'))
        data = Path(file).read_bytes()
        name = Path(file).name
        self.assertEqual(name in self.assets[tag], '--clobber' in args)
        timestamp = datetime.fromtimestamp(self.now + 60, timezone.utc).isoformat()
        self.assets[tag][name] = dict(data=data, size=len(data), name=name,
                                      state='uploaded', created_at=timestamp)

    def test_seat_worker_promotion_and_invalid_images(self):
        name = "host.session.seats"
        self.pins["modules"].append(dict(id=name, contract="linux-seat-worker/1", targets=[build.LINUX]))
        elf = bytearray(64)
        elf[:7] = b"\x7fELF\x02\x01\x01"
        elf[16:20] = b"\x03\0\x3e\0"
        elf[24] = 1
        header = b"LINUX-SEAT-1\n"
        worker = header + elf
        key = name + "--" + build.LINUX
        (self.directory / (key + ".bin")).write_bytes(worker)
        _, preview = self.run_job("pre-release")
        self.assertEqual(preview[key]["sha256"], r.digest(worker))
        _, stable = self.run_job("stable", requested=str(self.now))
        self.assertEqual(stable, preview)
        self.assertEqual(self.assets["modules-stable"][r.digest(worker)]["data"], worker)
        for invalid in [bytes(elf), header, worker[:-1], worker.replace(b"SEAT-1", b"SEAT-2"),
                        worker.replace(b"\x3e", b"\xb7"), header + elf[:24] + bytes(40)]:
            with self.assertRaisesRegex(ValueError, "seat worker"):
                r.checked(name, invalid, build.LINUX)
        with self.assertRaisesRegex(ValueError, "seat worker"):
            r.checked(name, worker, build.WINDOWS)

    def test_worker_role_and_platform(self):
        linux = "x86_64-unknown-linux-gnu"
        worker = b"STCORE03\ncore.vrr\n\x7fELF"
        r.checked("client.worker.vrr", worker, linux)
        with self.assertRaisesRegex(ValueError, "role"):
            r.checked("client.worker.hud", worker, linux)
        with self.assertRaisesRegex(ValueError, "payload"):
            r.checked("client.worker.vrr", worker, "x86_64-pc-windows-gnu")
        with self.assertRaisesRegex(ValueError, "size"):
            r.checked("client.worker.vrr", worker + bytes(16 << 20), linux)

    def run_job(self, action, offset=0, requested=''):
        channel = 'stable' if action == 'bootstrap' else action
        r.publish(self, self.pins, action, self.sha, self.keys[channel],
                  self.directory, self.now + offset, requested)
        data = self.assets['modules-' + channel]['latest.json']['data']
        return r.catalog(self.pins, channel, data)

    def test_manual_promotion_requires_the_exact_signed_preview(self):
        self.assertEqual(self.run_job('bootstrap')[1], {})
        original, modules = self.run_job('pre-release')
        self.payload.unlink()
        for bad in ['', '1']:
            with self.assertRaises(ValueError):
                self.run_job('stable', requested=bad)
        index, promoted = self.run_job('stable', requested=str(self.now))
        self.assertEqual(index['source'], original['source'])
        self.assertEqual(modules, promoted)
        self.assertEqual(self.assets['modules-stable'][r.digest(b'[123]')]['data'], b'[123]')
        self.assertEqual(self.run_job('bootstrap'), (index, promoted))

    def test_identical_rebuild_and_new_commit_do_not_publish(self):
        original = self.run_job('pre-release')
        with patch.object(self, 'upload', side_effect=AssertionError):
            self.assertEqual(self.run_job('pre-release', 5), original)
            self.sha = 'b' * 40
            self.assertEqual(self.run_job('pre-release', 100), original)
        self.assertEqual(len(self.assets['modules-pre-release']), 2)

    def test_only_changed_module_advances(self):
        self.pins['modules'].append(dict(id='host.management.console', contract='web/1', targets=['any']))
        (self.directory / 'host.management.console--any.bin').write_bytes(b'WEB01\nhello')
        before = self.run_job('pre-release')[1]
        self.run_job('stable', requested=str(self.now))
        self.payload.write_bytes(b'[456]')
        with self.assertRaises(ValueError):
            self.run_job('pre-release', 10)
        self.sha = 'b' * 40
        after = self.run_job('pre-release', 10)[1]
        self.assertEqual(before['host.management.console--any'], after['host.management.console--any'])
        self.assertNotEqual(before['host.input.devices--any']['version'], after['host.input.devices--any']['version'])
        self.assertEqual(self.run_job('stable', requested=str(self.now + 10))[1], after)
        self.assertEqual(len(self.assets['modules-pre-release']), 4)
        self.sha = 'c' * 40
        self.payload.write_bytes(b'[789]')
        self.run_job('pre-release', 20)
        self.sha = 'd' * 40
        self.payload.write_bytes(b'[456]')
        self.run_job('pre-release', 30)
        self.assertEqual(self.run_job('stable', requested=str(self.now + 30))[1], after)

    def test_missing_artifact(self):
        self.payload.unlink()
        with self.assertRaises(ValueError):
            self.run_job('pre-release')
        self.assertFalse(self.releases)

    def test_corrupt_payload(self):
        self.run_job('pre-release')
        self.assets['modules-pre-release'][r.digest(b'[123]')]['data'] = b'[456]'
        with self.assertRaises(ValueError):
            self.run_job('stable', requested=str(self.now))
        self.assertNotIn('modules-stable', self.releases)

    def test_public_channel_checks_all_artifacts(self):
        def read(url, limit):
            tag, name = url.split('/')[-2:]
            return self.assets[tag][name]['data']

        with patch.object(check_beta, 'read', read):
            self.run_job('bootstrap')
            with self.assertRaisesRegex(ValueError, 'missing'):
                check_beta.channel(self.pins, 'stable')
            self.run_job('pre-release')
            self.run_job('stable', requested=str(self.now))
            self.assertIn('1 verified', check_beta.channel(self.pins, 'stable'))
            self.assets['modules-stable'][r.digest(b'[123]')]['data'] = b'[456]'
            with self.assertRaisesRegex(ValueError, 'bad payload'):
                check_beta.channel(self.pins, 'stable')

    def test_anonymous_installer_check(self):
        from io import BytesIO
        data = b'MZdemo'
        asset = dict(name='TsukiSetup.exe', state='uploaded', size=len(data), digest='sha256:' + r.digest(data))
        items = [dict(tag_name='v1.0.0', draft=False, immutable=True, assets=[asset])]
        with patch.object(check_beta, 'read', side_effect=lambda *args: r.encode(items)), \
                patch.object(check_beta, 'urlopen', side_effect=lambda *args, **kw: BytesIO(data)):
            self.assertIn('TsukiSetup.exe', check_beta.installer('Nonary/Tsuki'))
            asset['digest'] = 'sha256:' + '0' * 64
            with self.assertRaisesRegex(ValueError, 'digest'):
                check_beta.installer('Nonary/Tsuki')
            items.clear()
            with self.assertRaisesRegex(ValueError, 'no public'):
                check_beta.installer('Nonary/Tsuki')

    def test_split_platform_releases_require_both_real_installers(self):
        from io import BytesIO
        items = []
        data = {'TsukiSetup.run': b'\x7fELF\x02\x01demo', 'TsukiSetup.exe': b'MZdemo'}
        for name, payload in data.items():
            asset = dict(name=name, state='uploaded', size=len(payload), digest='sha256:' + r.digest(payload))
            items.append(dict(tag_name=f'v1.0.{2 - len(items)}', draft=False, immutable=True, assets=[asset]))

        def download(url, **kw):
            return BytesIO(data[url.split('/')[-1]])

        with patch.object(check_beta, 'read', side_effect=lambda *args: r.encode(items)), \
                patch.object(check_beta, 'urlopen', side_effect=download):
            self.assertIn('v1.0.1 TsukiSetup.exe', check_beta.installer('Nonary/Tsuki'))
            self.assertIn('v1.0.2 TsukiSetup.run', check_beta.installer('Nonary/Tsuki', linux=True))
            items[0]['assets'][0]['digest'] = 'sha256:' + '0' * 64
            with self.assertRaisesRegex(ValueError, 'digest'):
                check_beta.installer('Nonary/Tsuki', linux=True)
            items[0]['assets'].append(dict(items[1]['assets'][0], state='incomplete'))
            with self.assertRaisesRegex(ValueError, 'missing'):
                check_beta.installer('Nonary/Tsuki')
            items[0]['immutable'] = False
            with self.assertRaisesRegex(ValueError, 'mutable'):
                check_beta.installer('Nonary/Tsuki')

    def test_wrong_key(self):
        self.keys['pre-release'] = self.keys['stable']
        with self.assertRaises(InvalidSignature):
            self.run_job('pre-release')
        self.assertFalse(self.releases)


if __name__ == '__main__':
    unittest.main()

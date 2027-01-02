"""Check anonymous Windows and Linux installer and signed module downloads from an app checkout."""
import hashlib
import json
from pathlib import Path
import re
from urllib.request import urlopen

from cryptography.exceptions import InvalidSignature

import release as r


def read(url, limit):
    with urlopen(url, timeout=60) as response:
        data = response.read(limit + 1)
    r.require(0 < len(data) <= limit, f'bad download size: {url}')
    return data


def installer(repo, *, linux=False):
    # Follow the same public Releases path as a new Windows user, not gh auth.
    releases = json.loads(read(f'https://api.github.com/repos/{repo}/releases?per_page=100', 8 << 20))
    product = repo.split('/')[1]
    name = product + ('Setup.run' if linux else 'Setup.exe')
    other = product + ('Setup.exe' if linux else 'Setup.run')
    for entry in releases:
        if entry['draft']:
            continue
        names = [a['name'] for a in entry['assets']]
        # Only an explicit, immutable release of the other platform may be
        # skipped. A malformed upload must never fall back to an older build.
        r.require(entry.get('immutable'), f"mutable release: {entry['tag_name']}")
        if names == [other]:
            continue
        r.require(names.count(name) == 1, f"expected one {name} on {entry['tag_name']}")
        break
    else:
        raise ValueError(f'no public application release for {name}')
    tag = entry['tag_name']
    r.require(re.fullmatch(r'v?\d+\.\d+\.\d+(?:-[\w.-]+)?', tag), f'unrecognized release tag: {tag}')
    asset = next((a for a in entry['assets'] if a['name'] == name), None)
    r.require(asset and asset['state'] == 'uploaded' and 0 < asset['size'] <= 512 << 20, f'missing {name} on {tag}')
    sha = hashlib.sha256()
    size = 0
    with urlopen(f'https://github.com/{repo}/releases/download/{tag}/{name}', timeout=60) as response:
        while block := response.read(1 << 20):
            if not size:
                magic = b'\x7fELF\x02\x01' if linux else b'MZ'
                r.require(block.startswith(magic), f'wrong installer format for {name}')
            size += len(block)
            r.require(size <= asset['size'], 'installer too large')
            sha.update(block)
    r.require(size == asset['size'] and asset.get('digest') == 'sha256:' + sha.hexdigest(),
              'installer size or GitHub digest mismatch')
    return f'{tag} {name} SHA-256 {sha.hexdigest()}'


def channel(pins, name):
    url = f'https://github.com/{pins["repository"]}/releases/download/modules-{name}'
    index, modules = r.catalog(pins, name, read(url + '/latest.json', 256 << 10))
    expected = r.inventory(pins)
    missing = expected.keys() - modules.keys()
    extra = modules.keys() - expected.keys()
    r.require(expected and not missing and not extra,
              f'{len(modules)} published, {len(expected)} expected, {len(missing)} missing, {len(extra)} unexpected')
    for key, (module, contract, target) in expected.items():
        meta = modules[key]
        r.require(meta['contract'] == contract, f'wrong contract: {key}')
        r.require(0 < meta['size'] <= 128 << 20, f'bad size: {key}')
        data = read(url + '/' + meta['sha256'], meta['size'])
        r.require(len(data) == meta['size'] and r.digest(data) == meta['sha256'], f'bad payload: {key}')
        r.checked(module, data, target)
    return f'{len(modules)} verified targets, release {index["stamp"]}'


def main():
    pins = json.loads(Path('updates/channels.json').read_text())
    repo = pins['repository'].removesuffix('-Modules')
    r.require(repo in ('Nonary/Tsuki', 'Nonary/Amaterasu') and pins['repository'] == repo + '-Modules',
              'run from a product checkout')
    checks = {'Windows x64': lambda: installer(repo),
              'Linux x64': lambda: installer(repo, linux=True),
              'Stable': lambda: channel(pins, 'stable'),
              'Pre-Release': lambda: channel(pins, 'pre-release')}
    failed = False
    for name, check in checks.items():
        try:
            print(f'{repo} {name}: PASS — {check()}')
        except (ValueError, KeyError, TypeError, OSError, InvalidSignature) as exc:
            failed = True
            print(f'{repo} {name}: FAIL — {str(exc) or type(exc).__name__}')
    return int(failed)


if __name__ == '__main__':
    raise SystemExit(main())

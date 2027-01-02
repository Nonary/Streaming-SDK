# GitHub module releases

[Amaterasu-Modules](https://github.com/Nonary/Amaterasu-Modules) and
[Tsuki-Modules](https://github.com/Nonary/Tsuki-Modules) host the updater feeds.
Each workflow checks out the application and its pinned SDK at the same source
revision in every job. Application releases are independent of module releases.

* **Pre-Release** checks main daily. A new application revision triggers read-only
  platform builds. The publisher checks the exact inventory and formats. Only
  a changed SHA-256 or contract advances a module version. Identical rebuilds
  leave the entire catalog alone. There are no per-build snapshot assets.
* **Stable** starts with a signed empty catalog. The app keeps its bundled
  modules until a maintainer chooses a tested Pre-Release. In the module repository
  open **Actions → Core module releases → Run workflow** on main. Select
  **stable** and enter the numeric Pre-Release ID from the release. Promotion checks
  the current signed Pre-Release, contracts and payload hashes and signs those exact
  bytes for Stable. An outdated ID fails. No timer promotes a build.
* **Verify** rebuilds main on new runners and compares each target with the
  signed Pre-Release without publishing or accessing signing keys. Run it while
  main matches the Pre-Release source to check reproducibility. Compiler, linker
  and dependency changes can legitimately affect output bytes.

The tags are `modules-pre-release` and `modules-stable`. Their Git commits belong
to the distribution repository. The signed `latest.json` records the application
source commit. Each app embeds the corresponding repository, public keys,
contracts and targets in `updates/channels.json`. Each distribution repository
uses separate main-only GitHub environments named after the tags. Provision a
distinct `MODULE_SIGNING_KEY` (hex-encoded 32-byte Ed25519 seed) in each.
Store recovery copies encrypted outside Git. Changing a key requires new app
pins. Internal signatures are independent of platform code signing.

Disable the distribution workflow to pause new versions. Existing assets
remain readable. Run `python3 -B modules/release/test_release.py` from the SDK
with Python and cryptography for offline checks. Private Rust ABI modules use
the [separate distribution publisher](../README.md).

## Beta acceptance from a clean installation

From **each application checkout**, run `python3 -B sdk/modules/release/check_beta.py`
with Python and `cryptography`. This read-only check uses no GitHub credentials.
It checks both Linux and Windows x64 installers, including betas. A platform-only
release must be immutable. The other platform keeps its previous release. The
checker verifies file format, size and GitHub digest for each, then verifies both
signed catalogs, exact target sets, contracts and payloads. It doesn't execute
anything or establish installer publisher identity. Empty Stable is a valid
bootstrap state, **not** a passing beta. A green check is only a prerequisite.

On a clean Windows x64 machine without developer tools, record the release tags,
installer hashes, OS, channel IDs and selected versions alongside the results:

1. As a signed-out visitor find the setup EXE in Releases (not source archives).
   Verify its Windows publisher, install with defaults, start from the Start menu
   and pair the two products. Confirm a stream starts without manual module setup.
2. On a fresh profile expect Stable and Install updates. Verify an automatic
   first check selects each newer eligible signed target without a manual click.
   Restart and verify activation. Repeat offline, then reconnect; bundled or last
   verified versions must still load. An empty feed and a failed check must look different.
3. Install a signed test plugin, review its identity and access, deny new access,
   then approve only the intended operation and revoke it. Verify the actual
   provider behavior after restart. Do not count a preconfigured worker as a fresh install.
4. Switch modules to Pre-Release, verify a different version applies on next load,
   then return to Stable. Check independent rollback and that Off persists across
   restarts and channel changes. Verify application notices and plugin channels
   separately. Leave a stream active during a scheduled module update.
5. Verify upgrading an older application preserves pairings, plugin grants and
   settings. Record whether an installer was required. An available-update notice
   or a successful module update is not an unattended application upgrade.

#!/usr/bin/env python3
"""Minimal, UI-independent plugin-settings/1 client. Uses only the Python standard library."""
import argparse
import json
from pathlib import Path
import subprocess
import sys


def request(command, *operation):
    # The companion is part of the trusted package. Pass an argument vector
    # directly so metadata and user input are never evaluated by a shell.
    result = subprocess.run([*command, "plugins", "manage", *operation],
                            stdout=subprocess.PIPE, timeout=60, check=True)
    if len(result.stdout) > 5 * 1024 * 1024 or not result.stdout.endswith(b"\n"):
        raise ValueError("Invalid companion response")
    records = result.stdout.splitlines()
    if not 1 <= len(records) <= 33 or any(len(r) >= 4 * 1024 * 1024 for r in records):
        raise ValueError("Invalid response size")
    for progress in records[:-1]:
        event = json.loads(progress)
        if "phase" not in event or "ok" in event:
            raise ValueError("Expected progress before the final record")
    reply = json.loads(records[-1])
    if reply["ok"] is not True:
        # A stale edit needs a new read and a decision by the user.
        raise ValueError(reply["message"])
    catalog = reply["state"].get("settings", {})
    if catalog.get("contract") != "plugin-settings/1":
        raise ValueError("This backend does not support plugin-settings/1")
    return {page["id"]: page for page in catalog["pages"]}


def edit(page, arguments):
    # Send the whole override map. Pinning a value equal to the default is
    # distinct from inheriting it across a subsequent package update.
    if arguments.reset:
        return {}
    if page["invalid"]:
        raise ValueError("Review the defaults and use --reset to repair this page first")
    values = {key: page["config"][key] for key in page["overridden"]}
    fields = {s["key"]: s for s in page["settings"]}
    for assignment in arguments.set:
        key, sep, value = assignment.partition("=")
        if not sep or key not in fields:
            raise ValueError(f"Expected a declared key=value, got {assignment!r}")
        field = fields[key]
        if field["kind"] == "choice" and value in field["choices"]:
            values[key] = value
        elif field["kind"] == "integer" and field["min"] <= int(value) <= field["max"]:
            values[key] = int(value)
        elif field["kind"] == "boolean" and value in ("true", "false"):
            values[key] = value == "true"
        else:
            raise ValueError(f"Unsupported value for {key}")
    return values


def show(page):
    print(f'{page["name"]}  [{page["id"]}]')
    if page["invalid"]:
        print("  Saved overrides need repair. Showing the defaults.")
    for field in page["settings"]:
        key = field["key"]
        if field["kind"] == "integer":
            options = f'{field["min"]} … {field["max"]}'
        elif field["kind"] == "choice":
            options = " / ".join(field["choices"])
        else:
            options = "true / false"
        value = json.dumps(page["config"][key], ensure_ascii=False)
        print(f'  {field["label"]}  {key}={value}  ({options})')
        if field["help"]:
            print("    " + field["help"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("backend", type=Path, help="Plugin manager or player companion")
    parser.add_argument("--app-id", help="Standalone manager application ID")
    parser.add_argument("--app-version", help="Standalone manager semantic version")
    parser.add_argument("--private-data", type=Path, help="Standalone app data directory")
    parser.add_argument("--bundled-plugins", type=Path, help="Trusted native package directory")
    parser.add_argument("owner", nargs="?", help="Plugin ID, omit to list all settings")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--set", metavar="KEY=VALUE", action="append", help="May be repeated")
    group.add_argument("--reset", action="store_true", help="Remove all overrides for this owner")
    args = parser.parse_args()
    if (args.set or args.reset) and not args.owner:
        parser.error("Choose a plugin ID before editing")
    command = [args.backend.resolve(strict=True)]
    if any(x is not None for x in (args.app_id, args.app_version, args.private_data, args.bundled_plugins)):
        if not args.app_id or not args.app_version:
            parser.error("Pass both --app-id and --app-version for the standalone manager")
        command.extend(["--app-id", args.app_id, "--app-version", args.app_version])
        for flag, path in [("--private-data", args.private_data), ("--bundled-plugins", args.bundled_plugins)]:
            if path is not None:
                command.extend([flag, path.resolve(strict=True)])
    pages = request(command, "state")
    if args.owner and args.owner not in pages:
        parser.error("No settings page for the specified owner")
    if args.set or args.reset:
        page = pages[args.owner]
        values = edit(page, args)
        pages = request(command, "save-settings", args.owner, page["revision"],
                        json.dumps(values, ensure_ascii=False, separators=(",", ":")))
    for page in pages.values():
        if not args.owner or page["id"] == args.owner:
            show(page)


if __name__ == "__main__":
    try:
        main()
    except (KeyError, ValueError, OSError, subprocess.SubprocessError) as error:
        sys.exit(str(error))

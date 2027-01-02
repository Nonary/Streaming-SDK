"""Exercise the portable launcher up to Bubblewrap, without mounting anything."""
import json
import os
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class DriverManifests(unittest.TestCase):
    def test_private_usr(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paths = []
            for n, library in enumerate(("/usr/bin/env", "libdriver.so", "../lib/driver.so",
                                         "/opt/driver.so", "/usr/missing-icd-test.so", None)):
                path = root / f"{n}.json"
                path.write_text(json.dumps({"ICD": {"library_path": library, "api_version": "1.3"}}))
                paths.append(path)
            malformed = root / "bad.json"
            malformed.write_text("{")
            paths.append(malformed)
            original = paths[0].read_bytes()
            with patch.object(Path, "glob", return_value=paths), patch.object(os, "execv") as launch:
                runpy.run_path(str(Path(__file__).with_name("runtime.py")))
            args = launch.call_args.args[1]
            self.assertEqual(args.count("--ro-bind-data"), 1)
            i = args.index("--ro-bind-data")
            with os.fdopen(int(args[i + 1]), "rb") as manifest:
                self.assertTrue(os.get_inheritable(manifest.fileno()))
                self.assertEqual(json.load(manifest), {"ICD": {
                    "library_path": "/host-usr/bin/env", "api_version": "1.3"}})
            self.assertEqual(args[i + 2], paths[0])
            self.assertEqual(paths[0].read_bytes(), original)

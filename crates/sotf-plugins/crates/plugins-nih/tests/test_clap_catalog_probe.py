"""Failure handling for the packaged native CLAP probe."""

import contextlib
import io
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

import run_clap_catalog_probe as probe


class CatalogProbeFailures(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        include = root / "include"
        (include / "clap").mkdir(parents=True)
        (include / "clap/clap.h").touch()
        self.directory = root / "catalog"
        self.binary = self.directory / "sotf_gain.clap/Contents/MacOS/sotf_gain"
        self.binary.parent.mkdir(parents=True)
        self.binary.touch()
        self.env = mock.patch.dict(os.environ, {"CLAP_INCLUDE_DIR": str(include), "CC": "clang"})
        self.env.start()
        self.addCleanup(self.env.stop)
        self.platform = mock.patch.object(probe.sys, "platform", "darwin")
        self.platform.start()
        self.addCleanup(self.platform.stop)

    def run_probe(self, host_result):
        def run(command, **kwargs):
            if command[0] == "clang":
                return subprocess.CompletedProcess(command, 0)
            if isinstance(host_result, Exception):
                raise host_result
            return subprocess.CompletedProcess(command, host_result, "", "host failure")

        with mock.patch.object(probe.subprocess, "run", side_effect=run), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()):
            return probe.main(self.directory, ["gain"])

    def test_host_failure_fails_catalog(self):
        self.assertEqual(self.run_probe(1), 1)

    def test_host_timeout_fails_catalog(self):
        self.assertEqual(self.run_probe(subprocess.TimeoutExpired("host", 30)), 1)

    def test_missing_bundle_fails_catalog(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(probe.main(self.directory, ["gain", "eq"]), 1)

    def test_missing_macos_executable_fails_catalog(self):
        self.binary.unlink()
        with mock.patch.object(probe.subprocess, "run", return_value=None), \
                contextlib.redirect_stdout(io.StringIO()), \
                contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(probe.main(self.directory, ["gain"]), 1)

    def test_unsupported_platform_is_explained(self):
        with mock.patch.object(probe.sys, "platform", "linux"):
            with self.assertRaisesRegex(SystemExit, "requires macOS"):
                probe.main(self.directory, ["gain"])


if __name__ == "__main__":
    unittest.main()

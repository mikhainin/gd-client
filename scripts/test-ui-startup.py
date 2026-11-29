#!/usr/bin/python3
"""Exercise startup smoke timing and target selection without launching Qt."""

from contextlib import redirect_stdout
import io
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch


ROOT = Path(__file__).resolve().parents[1]
runner = runpy.run_path(str(ROOT / "scripts/smoke-ui-startup.py"))


class StartupTests(unittest.TestCase):
    def simulate(self, ready_after, crash_after=None):
        now = 0.0

        def sleep(seconds):
            nonlocal now
            now += seconds

        class Process:
            def __init__(self, command, env, stdout, **_):
                self.ui = command[0] != "dbus-daemon"
                self.pid = 2 if self.ui else 1
                self.returncode = None
                self.started = now
                self.stdout = stdout
                self.ready = False
                if not self.ui:
                    Path(env["DBUS_SESSION_BUS_ADDRESS"].removeprefix("unix:path=")).touch()

            def poll(self):
                elapsed = now - self.started
                if self.ui and self.returncode is None:
                    if elapsed >= ready_after and not self.ready:
                        self.stdout.write("gdrive-ui startup complete\n")
                        self.stdout.flush()
                        self.ready = True
                    if crash_after is not None and elapsed >= crash_after:
                        self.returncode = -11
                return self.returncode

            def terminate(self):
                self.returncode = -15

            def wait(self, timeout):
                return self.returncode

        with tempfile.TemporaryDirectory(prefix="startup-runner-test-") as directory:
            artifacts = Path(directory) / "artifacts"
            with patch.object(runner["time"], "monotonic", lambda: now), \
                    patch.object(runner["time"], "sleep", sleep), \
                    patch.object(runner["subprocess"], "Popen", Process), \
                    redirect_stdout(io.StringIO()):
                try:
                    runner["smoke"](Path("/unused-ui"), artifacts)
                except RuntimeError:
                    result = json.loads(next(artifacts.glob("run-*/result.json")).read_text())
                    self.assertFalse(result["success"])
                    raise
            result = json.loads(next(artifacts.glob("run-*/result.json")).read_text())
            return now, result

    def test_slow_readiness_gets_seven_additional_seconds(self):
        elapsed, result = self.simulate(ready_after=8)
        self.assertTrue(result["success"])
        self.assertGreaterEqual(elapsed, 15)
        self.assertGreaterEqual(result["aliveSeconds"], 7)

    def test_crash_after_slow_readiness_fails(self):
        with self.assertRaisesRegex(RuntimeError, "ui exited early \\(-11\\)"):
            self.simulate(ready_after=8, crash_after=10)

    def test_readiness_deadline_is_not_extended(self):
        with self.assertRaisesRegex(RuntimeError, "within 15 seconds"):
            self.simulate(ready_after=16)

    def test_target_override_selects_current_binary_and_artifacts(self):
        with tempfile.TemporaryDirectory(prefix="startup-target-test-") as directory:
            target = Path(directory) / "custom target"
            with patch.dict(os.environ, {"CARGO_TARGET_DIR": str(target)}), \
                    patch("sys.argv", ["smoke-ui-startup.py"]), \
                    patch.dict(runner["main"].__globals__, {"smoke": Mock()}) as globals_:
                runner["main"]()
                globals_["smoke"].assert_called_once_with(
                    target / "release/gdrive-ui", target / "startup-smoke",
                )
                recipe = subprocess.run(
                    ["make", "--no-print-directory", "-n", "smoke", "install"],
                    cwd=ROOT, capture_output=True, text=True, check=True, timeout=5,
                ).stdout
            self.assertIn(f'--bin "{target}/release/gdrive-ui"', recipe)
            self.assertIn(f'--artifacts "{target}/startup-smoke"', recipe)
            self.assertIn(f'ls -1 "{target}/debian"/*.deb', recipe)
            self.assertIn(f'sudo apt install "{target}/debian"/*.deb', recipe)


if __name__ == "__main__":
    unittest.main()

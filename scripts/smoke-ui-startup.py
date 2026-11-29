#!/usr/bin/env python3
"""Start an ordinary UI binary on an isolated bus without taking any actions."""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


ROOT = Path(__file__).resolve().parents[1]


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait(timeout=3)


def smoke(binary, artifacts):
    run = artifacts.resolve() / f"run-{uuid.uuid4().hex[:12]}"
    run.mkdir(parents=True, mode=0o700)
    print(f"Artifacts: {run}", flush=True)
    children = []
    result = {"success": False}
    with ExitStack() as stack:
        state = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="gdrive-startup-")))
        for name in ("config", "data", "cache", "runtime", "empty"):
            (state / name).mkdir(mode=0o700)
        address = f"unix:path={state / 'bus'}"
        environment = {
            "PATH": os.defpath, "LANG": "C.UTF-8", "HOME": str(state),
            "XDG_CONFIG_HOME": str(state / "config"),
            "XDG_DATA_HOME": str(state / "data"),
            "XDG_CACHE_HOME": str(state / "cache"),
            "XDG_RUNTIME_DIR": str(state / "runtime"),
            "XDG_DATA_DIRS": str(state / "empty"),
            "XDG_CONFIG_DIRS": str(state / "empty"),
            "DBUS_SESSION_BUS_ADDRESS": address,
            "QT_QPA_PLATFORM": "offscreen", "QT_QUICK_BACKEND": "software",
            "QT_QUICK_CONTROLS_STYLE": "Fusion",
            "QT_QPA_PLATFORMTHEME": "generic", "RUST_LOG": "info",
        }
        # No service directories: startup cannot activate the installed daemon
        # or desktop services, even when run from a signed-in desktop session.
        config = state / "bus.conf"
        config.write_text(
            f"<busconfig><type>session</type><listen>{address}</listen>"
            "<auth>EXTERNAL</auth><policy context=\"default\">"
            "<allow own=\"*\"/><allow send_destination=\"*\"/>"
            "<allow receive_sender=\"*\"/></policy></busconfig>"
        )

        def launch(name, command):
            log = stack.enter_context((run / f"{name}.log").open("w"))
            child = subprocess.Popen(
                command, env=environment, cwd=state,
                stdout=log, stderr=subprocess.STDOUT,
            )
            children.append((name, child))
            stack.callback(stop, child)
            return child

        def alive():
            for name, child in children:
                if child.poll() is not None:
                    raise RuntimeError(f"{name} exited early ({child.returncode})")

        try:
            launch("bus", ["dbus-daemon", "--nofork", f"--config-file={config}"])
            deadline = time.monotonic() + 5
            while not (state / "bus").exists():
                alive()
                if time.monotonic() >= deadline:
                    raise RuntimeError("private bus startup timed out")
                time.sleep(0.05)
            launch("ui", [str(binary)])
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline:
                alive()
                if "gdrive-ui startup complete" in (run / "ui.log").read_text():
                    break
                time.sleep(0.05)
            else:
                raise RuntimeError("UI did not finish startup within 15 seconds")
            ready_at = time.monotonic()
            # Cover initial requests and two polling intervals after readiness,
            # including when QML loading itself took more than seven seconds.
            while time.monotonic() - ready_at < 7:
                alive()
                time.sleep(0.05)
            alive()
            result = {
                "success": True, "windowLoaded": True,
                "aliveSeconds": round(time.monotonic() - ready_at, 2),
            }
            print("PASS: production UI window loaded and survived startup without actions")
        except Exception as error:
            result["error"] = str(error)
            raise
        finally:
            result["processes"] = [
                {"name": name, "pid": child.pid, "returncode": child.poll()}
                for name, child in children
            ]
            (run / "result.json").write_text(json.dumps(result, indent=2))


def main():
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=target / "release/gdrive-ui")
    parser.add_argument("--artifacts", type=Path, default=target / "startup-smoke")
    args = parser.parse_args()
    try:
        smoke(args.bin.resolve(), args.artifacts)
    except Exception as error:
        parser.exit(1, f"FAIL: {error}\n")


if __name__ == "__main__":
    main()

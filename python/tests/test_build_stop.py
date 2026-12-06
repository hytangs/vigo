"""How a timeout or interruption stops a City build."""
from __future__ import annotations

import _thread
import contextlib
import io
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest.mock import patch

from vigo import _process
from vigo.progress import run_with_progress

# Stands in for the engine: it builds until its input closes, then removes
# its unfinished City and ends with the given status.
ENGINE = """
import pathlib, sys
assert sys.argv[-1] == "--parent-pipe", sys.argv
staging = pathlib.Path(sys.argv[1])
staging.mkdir()
print("[city] Compiling", file=sys.stderr, flush=True)
sys.stdin.read()
staging.rmdir()
print("The build was interrupted.", file=sys.stderr, flush=True)
sys.exit(int(sys.argv[2]))
"""

# A runtime without --parent-pipe: it cleans up on SIGTERM.
RUNTIME = """
import pathlib, signal, sys, time
staging = pathlib.Path(sys.argv[1])
def stop(*_):
    staging.rmdir()
    sys.exit(1)
signal.signal(signal.SIGTERM, stop)
staging.mkdir()
time.sleep(60)
"""

# Ignores every request to stop.
STUCK = """
import signal, sys, time
if hasattr(signal, "SIGTERM"):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
time.sleep(60)
"""


def _quiet(command: list[str], *, timeout: float, parent_pipe: bool) -> subprocess.CompletedProcess[str]:
    return _process.run(command, timeout=timeout, environment=os.environ, parent_pipe=parent_pipe)


def _shown(command: list[str], *, timeout: float, parent_pipe: bool) -> subprocess.CompletedProcess[str]:
    with patch.dict(sys.modules, {"tqdm": None, "tqdm.auto": None}), \
            contextlib.redirect_stderr(io.StringIO()):
        return run_with_progress(command, timeout=timeout, environment=os.environ, parent_pipe=parent_pipe)


class BuildStopTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.staging = Path(self.temporary.name) / ".city.vigo-building"
        self.addCleanup(self.temporary.cleanup)

    def engine(self, status: int) -> list[str]:
        return [sys.executable, "-c", ENGINE, str(self.staging), str(status)]

    def started(self) -> None:
        deadline = time.monotonic() + 30
        while not self.staging.exists():
            self.assertLess(time.monotonic(), deadline, "the build did not start")
            time.sleep(0.01)

    def test_a_timeout_closes_the_parent_pipe_and_waits_for_cleanup(self) -> None:
        for run in (_quiet, _shown):
            with self.subTest(run.__name__), self.assertRaises(subprocess.TimeoutExpired):
                run(self.engine(1), timeout=1.0, parent_pipe=True)
            self.assertFalse(self.staging.exists(), "the build removed its unfinished City first")

    def test_a_build_that_publishes_while_stopping_has_finished(self) -> None:
        for run in (_quiet, _shown):
            with self.subTest(run.__name__):
                completed = run(self.engine(0), timeout=1.0, parent_pipe=True)
                self.assertEqual(completed.returncode, 0)
                self.assertIn("interrupted", completed.stderr)

    def test_an_interruption_stops_the_build_before_it_propagates(self) -> None:
        for run in (_quiet, _shown):
            with self.subTest(run.__name__):
                waiting = threading.Thread(target=lambda: (self.started(), _thread.interrupt_main()))
                waiting.start()
                with self.assertRaises(KeyboardInterrupt):
                    run(self.engine(1), timeout=60, parent_pipe=True)
                waiting.join()
                self.assertFalse(self.staging.exists())

    @unittest.skipIf(sys.platform == "win32", "Windows processes cannot handle SIGTERM")
    def test_a_runtime_without_the_pipe_receives_sigterm(self) -> None:
        for run in (_quiet, _shown):
            with self.subTest(run.__name__):
                command = [sys.executable, "-c", RUNTIME, str(self.staging)]
                waiting = threading.Thread(target=self.started)
                waiting.start()
                with self.assertRaises(subprocess.TimeoutExpired):
                    run(command, timeout=2.0, parent_pipe=False)
                waiting.join()
                self.assertFalse(self.staging.exists())

    def test_a_build_that_will_not_stop_is_killed(self) -> None:
        processes: list[subprocess.Popen[str]] = []
        original = subprocess.Popen

        def spawn(*args, **kwargs):
            process = original(*args, **kwargs)
            processes.append(process)
            return process

        with patch.object(_process, "STOP_GRACE", 0.5), \
                patch("vigo._process.subprocess.Popen", side_effect=spawn):
            for parent_pipe in (True, False):
                started = time.monotonic()
                with self.assertRaises(subprocess.TimeoutExpired):
                    _quiet([sys.executable, "-c", STUCK], timeout=0.5, parent_pipe=parent_pipe)
                self.assertLess(time.monotonic() - started, 20)
        self.assertTrue(processes)
        self.assertTrue(all(process.poll() is not None for process in processes))

    def test_a_second_interruption_kills_the_build_at_once(self) -> None:
        def interrupt_twice() -> None:
            time.sleep(0.5)
            _thread.interrupt_main()
            time.sleep(0.5)
            _thread.interrupt_main()

        interrupting = threading.Thread(target=interrupt_twice)
        interrupting.start()
        started = time.monotonic()
        with self.assertRaises(KeyboardInterrupt):
            _quiet([sys.executable, "-c", STUCK], timeout=60, parent_pipe=True)
        interrupting.join()
        self.assertLess(time.monotonic() - started, _process.STOP_GRACE)


if __name__ == "__main__":
    unittest.main()

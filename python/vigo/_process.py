"""City build processes, and how a timeout or interruption stops one.

A build runs in its own process group. Stopping it asks it to stop and waits
while it removes its unfinished City and puts back the City it was replacing.
Only a build that outlasts the grace period, or a second interruption while
waiting, is killed; the next build then removes what it left.
"""
from __future__ import annotations

import contextlib
import os
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping, Sequence
from typing import IO, Any

# A build asked to stop normally ends within a second; removing a large
# unfinished City can take longer on a slow disk.
STOP_GRACE = 30.0

# The engine stops a build as if interrupted when its standard input closes,
# including when this process ends without stopping it.
PARENT_PIPE = "--parent-pipe"


def start(
    command: Sequence[str],
    *,
    environment: Mapping[str, str],
    parent_pipe: bool,
    stdout: IO[Any] | int,
    stderr: IO[Any] | int,
) -> subprocess.Popen[str]:
    """Start ``command`` in a new process group; with ``parent_pipe``, give
    the engine an input that closes when it should stop."""

    return subprocess.Popen(
        [*command, *([PARENT_PIPE] if parent_pipe else [])],
        stdin=subprocess.PIPE if parent_pipe else None,
        stdout=stdout,
        stderr=stderr,
        text=True,
        encoding="utf-8",
        env=dict(environment),
        start_new_session=os.name != "nt",
        creationflags=getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0),
    )


def run(
    command: Sequence[str],
    *,
    timeout: float,
    environment: Mapping[str, str],
    parent_pipe: bool,
) -> subprocess.CompletedProcess[str]:
    """Run a build and return its output. A build that publishes its City
    while it is being stopped for the timeout has finished."""

    with tempfile.TemporaryFile("w+t", encoding="utf-8") as output, \
            tempfile.TemporaryFile("w+t", encoding="utf-8") as errors:
        process = start(command, environment=environment, parent_pipe=parent_pipe,
                        stdout=output, stderr=errors)
        try:
            wait(process, timeout)
        except subprocess.TimeoutExpired:
            stop(process)
            if process.returncode != 0:
                raise
        except BaseException:
            stop(process)
            raise
        finally:
            close_input(process)
        output.seek(0)
        errors.seek(0)
        return subprocess.CompletedProcess(list(command), process.returncode, output.read(), errors.read())


def stop(process: subprocess.Popen[str]) -> None:
    """Stop ``process`` and wait for it to end."""

    try:
        if process.poll() is None and _ask(process):
            wait(process, STOP_GRACE)
    except subprocess.TimeoutExpired:
        pass
    finally:
        # Also reached by a second interruption while waiting.
        if process.poll() is None:
            _kill(process)
        process.wait()


def wait(process: subprocess.Popen[str], timeout: float) -> None:
    """``process.wait(timeout)`` that notices an interruption on every platform."""

    deadline = time.monotonic() + timeout
    while True:
        remaining = deadline - time.monotonic()
        try:
            process.wait(timeout=max(0.0, min(0.2, remaining)))
            return
        except subprocess.TimeoutExpired:
            if remaining <= 0.2:
                raise subprocess.TimeoutExpired(process.args, timeout) from None


def close_input(process: subprocess.Popen[str]) -> None:
    if process.stdin is not None:
        with contextlib.suppress(OSError):
            process.stdin.close()


def _ask(process: subprocess.Popen[str]) -> bool:
    """Ask the build to stop. False when it can only be killed."""

    if process.stdin is not None:
        close_input(process)
        return True
    if sys.platform == "win32":
        # Windows has no termination signal a process can handle.
        return False
    with contextlib.suppress(OSError):
        os.killpg(process.pid, signal.SIGTERM)
    return True


def _kill(process: subprocess.Popen[str]) -> None:
    # Kill the whole group, so no compiler the build started keeps running.
    if sys.platform == "win32":
        subprocess.run(
            ["taskkill", "/PID", str(process.pid), "/T", "/F"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False,
        )
    else:
        with contextlib.suppress(OSError):
            os.killpg(process.pid, signal.SIGKILL)
    if process.poll() is None:
        process.kill()

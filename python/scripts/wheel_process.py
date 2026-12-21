"""Check every subprocess launched by an isolated platform-wheel test."""
from __future__ import annotations

import os
import subprocess
import sys
from importlib.util import find_spec
from pathlib import Path


def check_launch(expected: str, executable: str | bytes | None, command: object) -> None:
    if executable is not None:
        if os.fsdecode(executable) == expected:
            return
    elif isinstance(command, str):
        # Windows Popen can pass a null application name and one command
        # line to CreateProcess. Match the complete, possibly quoted argv[0].
        program = subprocess.list2cmdline([expected])
        if command == program or command.startswith(program + " "):
            return
    raise AssertionError(f"Unexpected process in platform wheel: {executable!r} {command!r}")


def install() -> None:
    spec = find_spec("vigo")
    if not spec or not spec.origin:
        raise AssertionError("Installed vigo package not found")
    engine = "vigo.exe" if os.name == "nt" else "vigo"
    expected = str(Path(spec.origin).resolve().parent / "_runtime" / engine)

    def audit(event, args):
        if event == "subprocess.Popen":
            check_launch(expected, args[0], args[1])

    sys.addaudithook(audit)

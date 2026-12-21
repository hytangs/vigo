"""Platform wheel verification must accept only its own native engine."""
import runpy
import subprocess
import sys
from pathlib import Path

import pytest

AUDIT = Path(__file__).resolve().parents[1] / "scripts/wheel_process.py"
check_launch = runpy.run_path(str(AUDIT))["check_launch"]


@pytest.mark.parametrize("directory", [r"C:\Temp", r"C:\Wheel tests\Python 3.12"])
def test_windows_implicit_executable(directory):
    engine = directory + r"\vigo\_runtime\vigo.exe"
    check_launch(engine, None, subprocess.list2cmdline([engine]))
    check_launch(engine, None, subprocess.list2cmdline([engine, "stream", "--city", "Test City"]))
    for program in ["node.exe", "cmd.exe", engine + ".cmd", r"C:\elsewhere\_runtime\vigo.exe"]:
        with pytest.raises(AssertionError, match="Unexpected process"):
            check_launch(engine, None, subprocess.list2cmdline([program, engine]))


def test_explicit_executable_is_authoritative():
    engine = "/wheel/vigo/_runtime/vigo"
    check_launch(engine, engine, [engine, "capabilities"])
    check_launch(engine, engine.encode(), [engine])
    for executable in ["node", "/other/_runtime/vigo", "", None]:
        with pytest.raises(AssertionError, match="Unexpected process"):
            check_launch(engine, executable, [engine])
    with pytest.raises(AssertionError, match="Unexpected process"):
        check_launch(engine, "node.exe", engine + " stream")


def test_real_subprocess_event(tmp_path):
    # Audit hooks are permanent, so exercise the platform's actual event in
    # a child interpreter. Stop at the hook before looking for an executable.
    code = f"""
import runpy, subprocess, sys
check = runpy.run_path({str(AUDIT)!r})["check_launch"]
class Seen(Exception):
    pass

def audit(event, args):
    if event == "subprocess.Popen":
        check(sys.argv[1], args[0], args[1])
        raise Seen

sys.addaudithook(audit)
try:
    subprocess.run([sys.argv[1], "stream", "--city", "Test City"], check=True)
except Seen:
    pass
else:
    raise AssertionError("Missing subprocess audit event")
"""
    target = tmp_path / "wheel with spaces" / "_runtime" / ("vigo.exe" if sys.platform == "win32" else "vigo")
    subprocess.run([sys.executable, "-I", "-c", code, str(target)], check=True)

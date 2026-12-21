from __future__ import annotations

import hashlib
import json
import os
import runpy
import subprocess
import sys
import tempfile
import venv
import zipfile
from pathlib import Path

if "--require-live" in sys.argv and not os.environ.get("VIGO_TEST_INPUTS"):
    raise SystemExit("VIGO_TEST_INPUTS is required for live wheel verification")

# Accept a concrete wheel or a directory containing exactly one wheel.
source = Path(sys.argv[1]).resolve()
if source.is_file():
    wheel = source
else:
    wheel, = source.glob("vigo-*.whl")
root_source = Path(__file__).resolve().parents[1]
patterns = runpy.run_path(str(root_source / "scripts/check-public-release.py"))["PRIVATE_PATTERNS"]
with zipfile.ZipFile(wheel) as archive:
    names = archive.namelist()
    manifest_name = "vigo/_runtime/manifest.json"
    bundled = manifest_name in names
    if "--require-bundled" in sys.argv and not bundled:
        raise SystemExit("Expected a self-contained platform wheel")
    if bundled:
        manifest = json.loads(archive.read(manifest_name))
        runtime_files = runpy.run_path(str(root_source / "vigo/_payload.py"))["runtime_files"]
        expected = {"vigo/_runtime/" + name for name in runtime_files(manifest)}
        if len(names) != len(set(names)) or {name for name in names if name.startswith("vigo/_runtime/")} != expected:
            raise SystemExit("Bundled payload differs from manifest")
        for name, digest in manifest["files"].items():
            if hashlib.sha256(archive.read("vigo/_runtime/" + name)).hexdigest() != digest:
                raise SystemExit("Bundled checksum mismatch: " + name)
    for name in names:
        data = archive.read(name)
        if str(Path.home()).encode() in data or any(pattern.search(data.decode("utf-8", errors="replace")) for pattern in patterns):
            raise SystemExit("Private value in wheel member: " + name)

with tempfile.TemporaryDirectory(prefix="vigo-wheel-") as directory:
    root = Path(directory)
    venv.EnvBuilder(with_pip=True).create(root / "environment")
    executable = root / "environment" / ("Scripts/python.exe" if sys.platform == "win32" else "bin/python")
    subprocess.run([str(executable), "-m", "pip", "install", "--no-index", "--no-deps", str(wheel)], check=True)
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith(("VIGO_", "PYTHON"))}
    environment.update(PATH="", NODE_OPTIONS="--invalid-host-option", VIGO_NATIVE_ROUTING_KERNEL="missing-host-kernel")
    code = "import importlib.metadata, vigo; assert importlib.metadata.version('vigo') == vigo.__version__; "
    guard = """
import sys
from pathlib import Path
def check_process(event, args):
    if event == "subprocess.Popen":
        engine = Path(args[0])
        if engine.name not in {"vigo", "vigo.exe"} or engine.parent.name != "_runtime":
            raise AssertionError(f"Unexpected process in platform wheel: {engine}")
sys.addaudithook(check_process)
"""
    if bundled:
        code = guard + code
        code += "runtime = vigo.resolve_runtime(); assert runtime.source == 'bundled'; print('Bundled runtime:', runtime.product_version); "
    code += "assert all(callable(getattr(vigo, name)) for name in ('open', 'build', 'compare')); print('Installed wheel import passed.')"
    subprocess.run([str(executable), "-I", "-c", code], cwd=root, env=environment, check=True)
    if bundled and os.environ.get("VIGO_TEST_INPUTS"):
        environment["VIGO_TEST_INPUTS"] = str(Path(os.environ["VIGO_TEST_INPUTS"]).resolve())
        # unittest is in the standard library, so the clean venv needs no test packages.
        # Without tqdm, Build progress prints plain stage lines, so every live test runs.
        code = guard + (
            "import runpy, unittest; "
            f"tests = Path({str(root_source / 'tests')!r}); "
            "cases = [runpy.run_path(str(tests / name))[case] for name, case in "
            "[('test_live_runtime.py', 'LiveRuntimeTest'), ('test_short_walk_runtime.py', 'ShortWalkRuntimeTest')]]; "
            "suite = unittest.TestSuite(unittest.defaultTestLoader.loadTestsFromTestCase(c) for c in cases); "
            "result = unittest.TextTestRunner(verbosity=2).run(suite); "
            "raise SystemExit(not result.wasSuccessful())"
        )
        subprocess.run([str(executable), "-I", "-c", code], cwd=root, env=environment, check=True)

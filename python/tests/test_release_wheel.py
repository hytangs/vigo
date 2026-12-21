"""Release artifacts must not silently mix wrapper and Engine revisions."""
import hashlib
import json
import runpy
import zipfile
from pathlib import Path

import pytest

validate = runpy.run_path(str(Path(__file__).resolve().parents[1] / "scripts/package-release.py"))["validate_wheel"]


def wheel_at(root, *, metadata="Name: vigo\nVersion: 1.0.0rc3\n", **overrides):
    names = {"vigo", "ENGINE-LICENSE", "ENGINE-NOTICE", "CCH-LICENSE", "CCH-NOTICE", "THIRD-PARTY-NOTICES"}
    manifest = {"schemaVersion": 2, "runtime": "rust", "analysisSchema": "vigo.analysis.v1",
                "sourceCommit": "a" * 40, "sourceDirty": False,
                "productVersion": "1.0.0-rc.3", "wheelPlatform": "macosx_14_0_arm64",
                "files": {name: hashlib.sha256(b"engine").hexdigest() for name in names}, **overrides}
    wheel = root / "vigo-1.0.0rc3-py3-none-macosx_14_0_arm64.whl"
    with zipfile.ZipFile(wheel, "w") as archive:
        archive.writestr("vigo/_runtime/manifest.json", json.dumps(manifest))
        for name in names:
            archive.writestr(f"vigo/_runtime/{name}", b"engine")
        archive.writestr("vigo-1.0.0rc3.dist-info/METADATA", metadata)
    return wheel


@pytest.mark.parametrize("newline", ["\n", "\r\n"])
def test_exact_release_bundle(tmp_path, newline):
    metadata = newline.join(["Name: vigo", "Version: 1.0.0rc3", "", "Wheel description"])
    validate(wheel_at(tmp_path, metadata=metadata), "a" * 40, "1.0.0-rc.3", "1.0.0rc3")


@pytest.mark.parametrize("metadata", [
    "Name: vigo\nVersion: 1.0.0rc1\n",
    "Name: vigo\nVersion: 1.0.0rc3\nVersion: 1.0.0rc3\n",
    "Name: vigo\n\nDescription with\nVersion: 1.0.0rc3\n",
])
def test_rejects_invalid_version_headers(tmp_path, metadata):
    with pytest.raises(ValueError, match="Wheel metadata differs"):
        validate(wheel_at(tmp_path, metadata=metadata), "a" * 40, "1.0.0-rc.3", "1.0.0rc3")


@pytest.mark.parametrize("changes", [
    {"sourceDirty": True}, {"sourceCommit": "b" * 40},
    {"productVersion": "0.5.2"}, {"wheelPlatform": "any"},
    {"files": {"vigo": "0" * 64}}, {"runtime": "node"}, {"schemaVersion": 1},
    {"analysisSchema": "unknown"},
])
def test_rejects_unintended_bundle(tmp_path, changes):
    with pytest.raises(ValueError):
        validate(wheel_at(tmp_path, **changes), "a" * 40, "1.0.0-rc.3", "1.0.0rc3")


def test_rejects_wrong_python_version(tmp_path):
    with pytest.raises(ValueError):
        validate(wheel_at(tmp_path), "a" * 40, "1.0.0-rc.3", "1.0.1")


@pytest.mark.parametrize("extra", ["node", "vigo.mjs", "vigo-routing-kernel.node"])
def test_rejects_script_runtime_in_native_wheel(tmp_path, extra):
    wheel = wheel_at(tmp_path)
    with zipfile.ZipFile(wheel, "a") as archive:
        archive.writestr(f"vigo/_runtime/{extra}", b"legacy")
    with pytest.raises(ValueError, match="Unexpected wheel runtime"):
        validate(wheel, "a" * 40, "1.0.0-rc.3", "1.0.0rc3")

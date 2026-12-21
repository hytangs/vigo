"""The complete runtime payload accepted by the platform-wheel build and release."""
from __future__ import annotations

from typing import Any

NOTICES = frozenset({"ENGINE-LICENSE", "ENGINE-NOTICE", "CCH-LICENSE", "CCH-NOTICE", "THIRD-PARTY-NOTICES"})


def runtime_files(manifest: dict[str, Any]) -> set[str]:
    executable = "vigo.exe" if manifest["wheelPlatform"].startswith("win") else "vigo"
    expected = {executable, *NOTICES}
    if (manifest.get("schemaVersion") != 2 or manifest.get("runtime") != "rust"
            or manifest.get("analysisSchema") != "vigo.analysis.v1"
            or set(manifest["files"]) != expected):
        raise ValueError("Expected only the standalone Rust engine and its license notices")
    return expected | {"manifest.json"}

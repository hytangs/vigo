"""Stage a headless runtime for a platform wheel; never run during import/install."""
from __future__ import annotations

import argparse
import hashlib
import json
import platform
import runpy
import shutil
import subprocess
import tempfile
from pathlib import Path

TARGETS = {
    ("Darwin", "arm64"): ("macosx_14_0_arm64", "aarch64-apple-darwin"),
    ("Linux", "aarch64"): ("manylinux_2_39_aarch64", "aarch64-unknown-linux-gnu"),
    ("Linux", "x86_64"): ("manylinux_2_39_x86_64", "x86_64-unknown-linux-gnu"),
    ("Windows", "AMD64"): ("win_amd64", "x86_64-pc-windows-msvc"),
}


def third_party_notices(engine: Path, rust_target: str) -> str:
    """Use the same locked dependency graph as the standalone package."""
    cargo = shutil.which("cargo") or str(Path.home() / ".cargo/bin" / ("cargo.exe" if platform.system() == "Windows" else "cargo"))
    # A target build only fetches its own dependencies. Unfiltered metadata also
    # tries to read crates for other platforms. Locked metadata may fetch sources
    # absent on clean runners; the lockfile remains authoritative.
    metadata = json.loads(subprocess.check_output(
        [cargo, "metadata", "--locked", "--no-default-features", "--features", "standalone", "--filter-platform", rust_target,
         "--format-version=1"],
        cwd=engine / "crates" / "vigo-runtime", text=True, timeout=180,
    ))
    standalone = Path(__file__).resolve().parents[2] / "scripts/package-standalone.py"
    _, notices = runpy.run_path(str(standalone))["dependency_notices"](metadata)
    return "\n".join(notices)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", type=Path, required=True)
    parser.add_argument("--output", type=Path, default=Path("build/headless"))
    args = parser.parse_args()
    engine, output = args.engine.resolve(), args.output.resolve()
    if output.exists():
        raise SystemExit("Runtime staging directory already exists; choose a new --output.")
    target = TARGETS.get((platform.system(), platform.machine()))
    if target is None:
        raise SystemExit("No bundled runtime target for this OS/CPU; use an external runtime.")
    wheel_platform, rust_target = target
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="headless-", dir=output.parent) as temporary:
        staged = Path(temporary)
        engine_executable = "vigo.exe" if platform.system() == "Windows" else "vigo"
        for source, name in (
            (f"target/release/{engine_executable}", engine_executable),
            ("LICENSE", "ENGINE-LICENSE"), ("NOTICE", "ENGINE-NOTICE"),
            ("vendor/cch/LICENSE", "CCH-LICENSE"),
            ("vendor/cch/NOTICE", "CCH-NOTICE"),
        ):
            shutil.copyfile(engine / source, staged / name)
        (staged / engine_executable).chmod(0o755)
        (staged / "THIRD-PARTY-NOTICES").write_text(third_party_notices(engine, rust_target), encoding="utf-8")
        # Probe the actual relocated binary through the SDK handshake.
        import sys
        sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
        from vigo.runtime import resolve_runtime
        runtime = resolve_runtime(staged)
        if runtime.command != (str((staged / engine_executable).resolve()),):
            raise SystemExit("The wheel must run its own Rust executable")
        caps = runtime.capabilities
        manifest = {
            "schemaVersion": 2, "productVersion": caps["productVersion"],
            "runtime": caps["runtime"], "analysisSchema": caps["output"]["analysisSchema"],
            "sourceCommit": subprocess.check_output(
                ["git", "-C", str(engine), "rev-parse", "HEAD"], text=True).strip(),
            "sourceDirty": bool(subprocess.check_output(
                ["git", "-C", str(engine), "status", "--porcelain"], text=True).strip()),
            "wheelPlatform": wheel_platform, "rustTarget": rust_target,
            "files": {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                      for p in sorted(staged.iterdir()) if p.is_file()},
        }
        (staged / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        shutil.copytree(staged, output)
    print(json.dumps({"platform": wheel_platform, "engine": caps["productVersion"],
                      "bytes": sum(p.stat().st_size for p in output.iterdir())}))


if __name__ == "__main__":
    main()

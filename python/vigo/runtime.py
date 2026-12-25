from __future__ import annotations

import copy
import json
import os
import re
import shutil
import subprocess
from collections.abc import Iterator, Mapping, Sequence
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path
from typing import Any, cast

from . import _process

VERSION = "1.1.0"
API_VERSION = "1.0"
CITY_FORMAT_VERSION = 1
RESULT_SCHEMA_VERSION = 1
_BUNDLED_RUNTIME = Path(__file__).resolve().parent / "_runtime"
PUBLIC_COMMANDS = (
    "build",
    "capabilities",
    "inspect",
    "route",
    "matrix",
    "reach",
    "stream",
    "compare",
)


class VigoError(RuntimeError):
    """A VIGO operation could not be completed."""


class VigoTimeoutError(VigoError, TimeoutError):
    """A VIGO operation exceeded its caller-supplied time limit."""


@dataclass(frozen=True, slots=True)
class RuntimeInfo:
    """The compatible VIGO runtime selected for this Python process."""

    product_version: str
    api_version: str
    source: str
    path: str
    command: tuple[str, ...] = field(repr=False)
    capabilities: Mapping[str, Any] = field(repr=False)


def _app_command(app: Path) -> tuple[str, ...] | None:
    app = app.expanduser().resolve()
    executables = (
        (app,) if app.is_file() else (
            app / "Contents" / "MacOS" / "VIGO Studio",
            app / "VIGO Studio.app" / "Contents" / "MacOS" / "VIGO Studio",
            app / "VIGO Studio.exe",
            app / "VIGO Studio",
        )
    )
    for executable in executables:
        resources = _app_resources(executable)
        engine = resources / "app" / "server" / ("vigo.exe" if executable.suffix == ".exe" else "vigo")
        if executable.is_file() and engine.is_file():
            return (str(engine.resolve()),)
    return None


def _app_resources(executable: Path) -> Path:
    if executable.parent.name == "MacOS" and executable.parent.parent.name == "Contents":
        return executable.parent.parent / "Resources"
    return executable.parent / "resources"


def _closed_environment(environment: Mapping[str, str]) -> dict[str, str]:
    return {
        key: value for key, value in environment.items()
        if re.fullmatch(
            r"PATH|HOME|USERPROFILE|HOMEDRIVE|HOMEPATH|APPDATA|LOCALAPPDATA|"
            r"SystemRoot|WINDIR|TEMP|TMP|TMPDIR|XDG_CONFIG_HOME|XDG_CACHE_HOME|"
            r"XDG_DATA_HOME|LANG|LANGUAGE|LC_[A-Z_]+|TZ", key, re.IGNORECASE
        )
    }


_ENGINE = "vigo.exe" if os.name == "nt" else "vigo"
_SCRIPT_HOSTS = {"node", "nodejs", "npm", "npx", "electron", "vigo studio"}
_SCRIPT_EXTENSIONS = {".js", ".cjs", ".mjs", ".bat", ".cmd"}


def _script_host(program: str) -> bool:
    path = Path(program)
    return path.stem.casefold() in _SCRIPT_HOSTS or path.suffix.casefold() in _SCRIPT_EXTENSIONS


def _check_command(command: Sequence[str]) -> None:
    """Reject script hosts before executing even a capabilities probe."""
    if not command or any(_script_host(arg) for arg in command):
        raise VigoError("VIGO Python requires the native Rust executable")
    executable = Path(shutil.which(command[0]) or command[0]).resolve()
    if _script_host(str(executable)):
        raise VigoError("Use the Rust vigo executable, not a script launcher")
    if executable.is_file():
        with executable.open("rb") as stream:
            header = stream.read(512)
        if header.startswith(b"#!") and (
            re.search(rb"\b(?:node(?:js)?|electron|npm|npx)\b", header.split(b"\n")[0], re.IGNORECASE)
            or re.search(rb"\b(?:ba|da|z|k)?sh\b", header.split(b"\n")[0])
        ):
            raise VigoError("A script launcher cannot provide the native VIGO runtime")


def _command_environment(command: Sequence[str]) -> dict[str, str]:
    _check_command(command)
    executable = Path(command[0]).resolve()
    # Keep the platform wheel, desktop and headless packages self-contained.
    if (executable.parent == _BUNDLED_RUNTIME.resolve()
            or executable.parent.parts[-2:] == ("app", "server")
            or (executable.parent / "vigo.mjs").is_file() and (executable.parent / "node").with_suffix(
                ".exe" if os.name == "nt" else ""
            ).is_file()):
        return _closed_environment(os.environ)
    return os.environ.copy()


def _path_command(value: str | os.PathLike[str]) -> tuple[str, ...] | None:
    path = Path(value).expanduser()
    if packaged := _app_command(path):
        return packaged
    if path.is_dir():
        path = path / _ENGINE
    if not path.is_file():
        return None
    if path.name == "vigo.mjs":
        # Older applications often save the CLI entry point as a locator.
        # Only the adjacent executable is launched, never this file.
        directory = path.resolve().parent
        options = [directory / _ENGINE]
        if directory.name == "public":
            options.extend([directory.parent / "server" / _ENGINE,
                            directory.parent / "target" / "release" / _ENGINE])
        return next(((str(item.resolve()),) for item in options if item.is_file()), None)
    if _script_host(str(path)):
        return None
    return (str(path.resolve()),)


def _explicit_command(command: tuple[str, ...]) -> tuple[str, ...] | None:
    if len(command) == 1 and Path(command[0]).expanduser().exists():
        return _path_command(command[0])
    if (len(command) == 2 and Path(command[0]).stem.casefold() in {"node", "nodejs"}
            and Path(command[1]).name == "vigo.mjs"):
        return _path_command(command[1])
    if not command or any(_script_host(part) for part in command):
        return None
    return command


def _candidates(
    explicit: str | os.PathLike[str] | Sequence[str] | None,
) -> Iterator[tuple[str, tuple[str, ...]]]:
    if explicit is not None:
        if isinstance(explicit, Sequence) and not isinstance(
            explicit, (str, bytes, os.PathLike)
        ):
            command = tuple(str(part) for part in explicit)
            if candidate_command := _explicit_command(command):
                yield "explicit", candidate_command
            return
        candidate = _path_command(cast(str | os.PathLike[str], explicit))
        if candidate:
            yield "explicit", candidate
        return

    configured = os.environ.get("VIGO_RUNTIME")
    if configured:
        configured_command = _path_command(configured)
        if configured_command:
            yield "environment", configured_command
        return

    configured_app = os.environ.get("VIGO_APP")
    if configured_app:
        configured_command = _app_command(Path(configured_app))
        if configured_command:
            yield "studio", configured_command
        return

    bundled = _path_command(_BUNDLED_RUNTIME)
    if bundled:
        yield "bundled", bundled
        return

    configured_engine = os.environ.get("VIGO_STANDALONE_PATH")
    if configured_engine:
        if selected := _path_command(configured_engine):
            yield "environment", selected
        return

    for app in (
        Path("/Applications/VIGO Studio.app"),
        Path.home() / "Applications/VIGO Studio.app",
    ):
        app_command = _app_command(app)
        if app_command:
            yield "studio", app_command

    installed = shutil.which("vigo")
    if installed:
        yield "path", (installed,)


def _run(
    command: Sequence[str],
    *arguments: str,
    timeout: float = 30.0,
    environment: Mapping[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    if environment is None:
        environment = _command_environment(command)
    try:
        return subprocess.run(
            [*command, *arguments],
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
            timeout=timeout,
            env=dict(environment),
        )
    except subprocess.TimeoutExpired as error:
        raise VigoTimeoutError(
            f"VIGO did not respond within {timeout:g} seconds"
        ) from error


def _command_identity(command: tuple[str, ...]) -> tuple[tuple[object, ...], ...]:
    identities = []
    executable = shutil.which(command[0]) or command[0]
    for part in (executable, *command[1:]):
        path = Path(part)
        try:
            stat = path.stat()
        except OSError:
            continue
        identities.append(
            (
                str(path.resolve()),
                stat.st_dev,
                stat.st_ino,
                stat.st_size,
                stat.st_mtime_ns,
                stat.st_ctime_ns,
            )
        )
    return tuple(identities)


def _native_capabilities(raw: dict[str, Any]) -> dict[str, Any]:
    """Adapt the advertised standalone features to City.supports()."""
    commands = raw.get("commands")
    output = raw.get("output")
    if (
        raw.get("runtime") != "rust" or raw.get("standalone") is not True
        or raw.get("cityFormat") != "vigo.city.v1"
        or not re.fullmatch(r"1\.[01]\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", str(raw.get("version", "")))
        or not isinstance(commands, list)
        or not all(name in commands for name in ("build", "info", "route", "matrix", "reach", "stream", "capabilities"))
        or not isinstance(output, dict) or output.get("analysisSchema") != "vigo.analysis.v1"
        or not isinstance(output.get("streamFormats"), list) or "analysis" not in output["streamFormats"]
        or output.get("requestServiceDate") is not True
        or not all(isinstance(raw.get(k), dict) for k in ("build", "route", "matrix", "reach", "flex", "monteCarlo"))
    ):
        raise VigoError("VIGO Python requires a native runtime with vigo.analysis.v1")
    for capability in ("flex", "monteCarlo"):
        if not isinstance(raw[capability].get("commands", []), list):
            raise VigoError(f"Invalid native {capability} capabilities")
    live = output.get("analysisRealtime", [])
    if not isinstance(live, list):
        raise VigoError("Invalid native realtime capabilities")
    queries = []
    for kind in ("route", "matrix", "reach"):
        entry = raw[kind]
        modes = entry.get("modes", raw.get("modes", []))
        times = entry.get("timePreferences", raw.get("timePreferences", []))
        if not isinstance(modes, list) or not isinstance(times, list):
            raise VigoError(f"Invalid native {kind} capabilities")
        query: dict[str, Any] = {
            "id": kind,
            "modes": {"available": modes},
            "time": {"available": times},
            "resident": True,
            "suppliedTransit": kind in live,
            "bike": "bike" in modes,
            "flex": kind in raw["flex"].get("commands", ()),
            "maxTransfers": raw["route"].get("transferControls") is True,
            "transitStreetCacheControl": kind != "reach",
            "suppliedTraffic": kind != "reach" and raw["matrix"].get("traffic") is True,
        }
        if kind in raw["monteCarlo"].get("commands", ()):
            query["monteCarlo"] = {"schema": "vigo.distribution.v1"}
        if kind == "matrix":
            query.update(journeys=entry.get("journeys"), journeyModes=entry.get("journeyModes", []))
        if kind == "route" and isinstance(entry.get("requestedAlternatives"), dict):
            query["alternatives"] = {**entry["requestedAlternatives"], "detailedChoices": True}
        queries.append(query)
    return {
        **raw, "productVersion": raw["version"], "apiVersion": API_VERSION,
        "cityFormatVersion": CITY_FORMAT_VERSION, "resultSchemaVersion": RESULT_SCHEMA_VERSION,
        "city": raw["build"], "queries": queries,
    }


@lru_cache(maxsize=8)
def _runtime_capabilities(
    command: tuple[str, ...],
    identity: tuple[tuple[object, ...], ...],
) -> dict[str, Any]:
    # The identity invalidates a successful handshake after a rebuild or upgrade.
    response = _run(command, "capabilities")
    try:
        capabilities = json.loads(response.stdout) if response.returncode == 0 else None
    except json.JSONDecodeError:
        capabilities = None
    if isinstance(capabilities, dict) and capabilities.get("schemaVersion") == "vigo.standalone.capabilities.v1":
        return _native_capabilities(capabilities)
    # Preserve explicit multi-argument protocol adapters. A discovered
    # executable must advertise the Rust analysis stream.
    if (
        len(command) == 1
        or not isinstance(capabilities, dict)
        or capabilities.get("schemaVersion") != "vigo.capabilities.v3"
        or capabilities.get("apiVersion") != API_VERSION
        or not re.fullmatch(r"(?:0\.5|1\.[01])\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?", str(capabilities.get("productVersion", "")))
        or capabilities.get("cityFormatVersion") != CITY_FORMAT_VERSION
        or capabilities.get("resultSchemaVersion") != RESULT_SCHEMA_VERSION
        or not isinstance(capabilities.get("publicCliCommands"), list)
        or any(
            name not in capabilities["publicCliCommands"] for name in PUBLIC_COMMANDS
        )
    ):
        raise VigoError("VIGO Python requires the native analysis stream or a compatible explicit adapter")
    output = capabilities.get("output")
    if (
        not isinstance(output, dict)
        or not isinstance(output.get("diagnostics"), list)
        or "trace" not in output["diagnostics"]
    ):
        raise VigoError("VIGO must advertise trace output for detailed Python Results")
    return capabilities


def resolve_runtime(
    runtime: RuntimeInfo | str | os.PathLike[str] | Sequence[str] | None = None,
    *,
    verify: bool = True,
) -> RuntimeInfo:
    """Find a VIGO runtime whose public API is compatible with this package."""

    if isinstance(runtime, RuntimeInfo):
        if runtime.command:
            _check_command(runtime.command)
        return runtime
    if isinstance(runtime, (str, os.PathLike)) and not Path(runtime).expanduser().exists():
        raise VigoError(
            f"No VIGO runtime at {Path(runtime).expanduser()}: pass a native executable, a headless "
            "runtime directory or a VIGO Studio app."
        )
    failures: list[str] = []
    for source, command in _candidates(runtime):
        if not verify:
            _check_command(command)
            return RuntimeInfo("unknown", API_VERSION, source, command[-1], command, {})
        try:
            capabilities = copy.deepcopy(
                _runtime_capabilities(command, _command_identity(command))
            )
        except (OSError, VigoError):
            failures.append(" ".join(command))
            continue
        return RuntimeInfo(
            product_version=capabilities["productVersion"],
            api_version=str(capabilities["apiVersion"]),
            source=source,
            path=command[-1],
            command=command,
            capabilities=capabilities,
        )

    detail = f" Checked: {', '.join(failures)}." if failures else ""
    raise VigoError(
        "No compatible VIGO runtime with the current stream API is available. "
        "Install the current platform wheel or set VIGO_RUNTIME to the Rust vigo executable with vigo.analysis.v1." + detail
    )


def run_build(
    runtime: RuntimeInfo,
    arguments: Sequence[str],
    *,
    timeout: float,
    progress: bool = False,
) -> None:
    """Build with the same executable that runs the City queries.

    A timeout or interruption stops the build and waits while it cleans up;
    see ``_process``. The engine also stops the build if this process ends.
    """

    command = runtime.command
    invocation = [*command, *arguments]
    environment = _command_environment(runtime.command)
    parent_pipe = "build" in (runtime.capabilities.get("commands") or [])
    try:
        if progress:
            from .progress import run_with_progress

            completed = run_with_progress(
                invocation, timeout=timeout, environment=environment, parent_pipe=parent_pipe,
            )
        else:
            completed = _process.run(
                invocation, timeout=timeout, environment=environment, parent_pipe=parent_pipe,
            )
    except subprocess.TimeoutExpired as error:
        raise VigoTimeoutError(
            f"The City build did not finish within {timeout:g} seconds and was stopped"
        ) from error
    if completed.returncode != 0:
        message = (
            completed.stderr.strip() or completed.stdout.strip() or "unknown error"
        )
        raise VigoError(message)

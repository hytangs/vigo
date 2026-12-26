# Changelog

## 1.1.0 — 2026-12-25

The corrected download replaces `build-5bca2e7c7b67`, in which transit queries
sent in a loop without a pause could run without the index that skips useless
rides, and in which a dated bicycle Matrix could leave out rides shortly after
midnight.

VIGO Python 1.1.0 bundles Engine 1.1.0 and keeps the same Python API. Builds
write compact Cities, which take a fraction of the space for their timetables,
and the first query on a City does less work. Existing Cities open unchanged.
VIGO Python 1.1 works with Engine 1.0 and 1.1; VIGO Python 1.0 accepts only
Engine 1.0.

## 1.0.6 — 2026-12-21

VIGO Python 1.0.6 bundles Engine 1.0.6 with fixes for endpoint-access builds
and conditional gate restrictions. The replacement wheels run the Rust
executable directly for builds, Route, Matrix and Reach. The public Python
query API is unchanged. An external engine must support `vigo.analysis.v1`.
Reinstall the replacement wheel with `--force-reinstall` and restart Python.

Transit Route, Matrix and Reach now accept a captured live Scenario. Matrix
honors the documented 100,000-pair limit and street distance bounds.

## 1.0.5 — 2026-12-19

VIGO Python 1.0.5 bundles Engine 1.0.5 and keeps the same Python API.
The corrected download replaces `build-c8fb410c9b24` and fixes driving with road closures and distance limits.
The engine overlaps timetable preparation with City opening, can repair departures after a realtime correction and streams bicycle index writes.

## 1.0.4 — 2026-12-17

VIGO Python 1.0.4 bundles Engine 1.0.4.
The engine applies more realtime predictions, routes the trips feeds add, and answers Studio journeys faster with the same responses.

- `Matrix(mode="walk", include_journeys=True)` returns each ready row's walk as a `journey`, with its street path when `include_geometry=True`, on runtimes whose Matrix capability lists `walk` in `journeyModes`. Other runtimes still return journeys for transit only.

## 1.0.3 — 2026-12-15

VIGO Python 1.0.3 bundles Engine 1.0.3. The Python API stays the same.
The engine routes Cities whose feeds declare different timezones and changes vehicles where they meet instead of riding past a transfer and back.

## 1.0.2 — 2026-12-14

VIGO Python 1.0.2 bundles Engine 1.0.2. The Python API stays the same.
The engine reuses compact timetable data across service dates and fixes access at stops reached through station links.

## 1.0.1 — 2026-12-05

VIGO Python 1.0.1 bundles Engine 1.0.1 and keeps the 1.0.0 API.

- A timeout or interruption during `vigo.build()` stops the build cleanly instead of killing it: Python asks the engine to stop and waits while it removes the unfinished City and keeps the City it was replacing. Previously the unfinished City stayed until the next build, and a build that was already finishing could still publish after `KeyboardInterrupt`. A second interruption, or a build still running 30 seconds later, is killed as before. A timed-out build that published its City before it could stop returns that City instead of raising `VigoTimeoutError`. The engine also stops the build when the Python process ends, for example on a notebook kernel restart, instead of continuing on its own.
- The Route reference says that `alternative_ranking="ranked"` can return a different primary journey from a request without alternatives: at equal arrival the engine prefers less walking to fewer boardings, with at most one more boarding.

## 1.0.0 — 2026-11-08

VIGO Python 1.0.0 supports Engine 1.0 (API 1.0, City format 1, Result schema 1) and publishes its metadata as `1.0.0` (PEP 440). Existing API defaults are unchanged.

### Building Cities

- `vigo.build()` runs the engine executable shipped with the runtime, which compiles the City in Rust without starting Node. Runtimes whose engine cannot build, such as Engine 0.5, still build through the runtime.
- `vigo.build(..., prepare_dates=[...])` compiles those service dates' timetables into the City, so their first queries need no preparation.
- `vigo.build()` checks that its GTFS and OSM files exist and refuses an existing City without `replace=True` before starting. Progress defaults to on in notebooks and terminals, and prints plain stage lines when `tqdm` is not installed.
- Bike-enabled builds: `street_modes="walk,bike"` or `"walk,drive,bike"`. Existing build defaults stay unchanged.

### Queries

- Opt-in Bike Route, Matrix and Reach, with profile, speed and stress options.
- Monte Carlo Route, Matrix and Reach through the resident Rust engine, including planned services and accessibility indicators. Distributions keep provenance and unreachable outcomes, export row-wise CSV, and compare marginal percentiles without constructing a second result table.
- Arrive-by Reach: `city.reach(destination=..., arrive_by="08:30", ...)` maps where a destination can be reached from by a deadline. An origin with `arrive_by`, or a destination without it, raises `InvalidQuery`, as the engine does. Older runtimes whose Reach capabilities lack `arrive_by` report `arrive_by_reach` from `supports()`. `Reach.origin` and `Reach.depart_at` default to `None`; a Reach with neither time still departs at 08:00.
- Transit uses one exact connection scan. GTFS frequency entries (`exact_times=0`) are fixed departures every headway, so Monte Carlo takes one sample per departure minute for them; only planned Scenario frequency services are randomly phased.
- `City.service_period()` returns the first and last dates with scheduled service.
- A query that needs a feature an older runtime lacks fails before it starts.

### Errors

- Clearer messages for a missing City directory, a scenario collection opened as a City, an incomplete City, a runtime path that does not exist, and a Route without `depart_at=` or `arrive_by=`.

### Packaging

- Platform wheels bundle Engine 1.0.0 from the same source commit: private Node, `vigo.mjs`, the native kernel and the `vigo` engine executable, which answers Reach and builds Cities. The engine includes bounded bicycle and driving searches and crash-safe City replacement.
- The walkthrough notebook builds its City from `./data` when none exists and picks a service date inside the timetable.

Earlier release records remain in Git history and the archived GitHub releases.

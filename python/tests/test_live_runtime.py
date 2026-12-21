"""Public synthetic integration fixture; enable with VIGO_TEST_INPUTS and VIGO_RUNTIME."""

from __future__ import annotations

import contextlib
import datetime as dt
import io
import json
import os
import subprocess
import tempfile
import unittest
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import patch

import vigo


def _one_shot(runtime, city, kind, request, arguments, timeout):
    """Independent CLI reference; production queries use only resident streams."""
    from vigo.runtime import _command_environment

    response = subprocess.run(
        [*runtime.command, kind, f"--city={city}", "--request=-", "--format=analysis", *arguments],
        input=json.dumps(request, allow_nan=False), text=True, encoding="utf-8",
        capture_output=True, check=True, timeout=timeout,
        env=_command_environment(runtime.command),
    )
    result = json.loads(response.stdout)
    return result if result.get("schema") == "vigo.distribution.v1" else result["trace"]


@unittest.skipUnless(
    os.environ.get("VIGO_TEST_INPUTS"),
    "set VIGO_TEST_INPUTS to the public CLI fixture directory",
)
class LiveRuntimeTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.temporary = tempfile.TemporaryDirectory(prefix="vigo-python-integration-")
        inputs = Path(os.environ["VIGO_TEST_INPUTS"])
        cls.build_progress = io.StringIO()
        with contextlib.redirect_stderr(cls.build_progress):
            cls.city = vigo.build(
                Path(cls.temporary.name) / "city",
                gtfs=inputs / "fixture.zip",
                osm=inputs / "fixture.osm.pbf",
                street_modes="walk,drive,bike",
                progress=True,
            )

    @classmethod
    def tearDownClass(cls) -> None:
        cls.city.close()
        cls.temporary.cleanup()

    def test_realtime_snapshot_is_pinned_reused_and_isolated(self) -> None:
        from vigo.model import _QueryStream
        update = {"tripId": "T1", "startDate": "20260715", "scheduleRelationship": "CANCELED"}
        source = {"feedTimestamp": int(dt.datetime.now(dt.timezone.utc).timestamp()), "tripUpdates": [update]}
        cancelled = self.city.scenario("cancel T1", live=source)
        update["tripId"] = "unknown"  # Mutating the caller's input cannot change a captured state.
        missed = self.city.scenario("unmatched", live=source)
        route = {"service_date": "2026-07-15", "max_walk_km": 0.2, "require_transit_ride": True}
        sent = []
        exchange = _QueryStream._exchange

        def inspect(stream, request_id, wire, deadline):
            sent.append(json.loads(wire))
            return exchange(stream, request_id, wire, deadline)

        with patch.object(_QueryStream, "_exchange", inspect):
            for clock in ({"depart_at": "07:55"}, {"arrive_by": "08:30"}):
                options = {**route, **clock}
                baseline = self.city.route("A", "B", **options)
                self.assertEqual(baseline.status, "ready")
                result = cancelled.route("A", "B", **options)
                self.assertEqual(result.status, "blocked")
                diagnostics = result.value["diagnostics"]
                self.assertEqual(diagnostics["realtimeRouting"]["canceledTrips"], 1)
                self.assertTrue(diagnostics["routingDataProvenance"]["realtimeApplied"])
                matrix = cancelled.matrix(["A"], ["B"], **options)
                self.assertEqual(matrix.rows[0]["status"], "blocked")
                self.assertEqual(matrix.to_dict()["diagnostics"]["realtime"]["canceledTrips"], 1)
                endpoint = {"origin": "A"} if "depart_at" in clock else {"destination": "B"}
                reach = cancelled.reach(**endpoint, **clock, service_date="2026-07-15",
                                        max_walk_km=0.2, raster_size=48, extent_radius_km=2)
                self.assertEqual(reach.to_dict()["diagnostics"]["realtime"]["canceledTrips"], 1)
                before = self.city.route("A", "B", **options)
                self.assertEqual(before.duration_minutes, baseline.duration_minutes)
                self.assertEqual(before.query["routingDataMode"], "scheduled")
        installs = [m for m in sent if m["kind"] == "realtimeInstall"]
        self.assertEqual(len(installs), 1)
        realtime = [m for m in sent if m.get("routingDataMode") == "realtime"]
        self.assertEqual(len(realtime), 6)
        self.assertEqual(len({m["realtimeGeneration"] for m in realtime}), 1)
        self.assertFalse(any("realtimeSnapshot" in m for m in realtime))

        expected = self.city.route("A", "B", depart_at="07:55", **route)
        for alternative in (missed, self.city.scenario("old", live={
            "tripUpdates": [{"tripId": "T1", "startDate": "20260715", "scheduleRelationship": "CANCELED"}],
            "feedTimestamp": 1,
        })):
            answer = alternative.route("A", "B", depart_at="07:55", **route)
            self.assertEqual(answer.duration_minutes, expected.duration_minutes)
            report = answer.value["diagnostics"]
            self.assertIn(report["realtimeRouting"]["status"], ("no_matches", "stale_fallback"))
            self.assertFalse(report["routingDataProvenance"]["realtimeApplied"])
        with self.assertRaises(vigo.VigoError):
            self.city.scenario("invalid", live={}).route("A", "B", depart_at="07:55", **route)
        self.assertEqual(cancelled.route("A", "B", depart_at="07:55", **route).status, "blocked")
        self.assertFalse(cancelled.supports(vigo.Route("A", "B", mode="walk")).supported)
        self.assertFalse(cancelled.supports(vigo.Route("A", "B", flex={})).supported)

    def test_realtime_matrix_uses_the_same_timetable_as_each_journey(self) -> None:
        options = {"service_date": "2026-07-15", "depart_at": "07:55", "max_walk_km": 0.2,
                   "require_transit_ride": True}
        live = self.city.scenario("delay", live={
            "feedTimestamp": int(dt.datetime.now(dt.timezone.utc).timestamp()),
            "tripUpdates": [{"tripId": "T1", "startDate": "20260715", "delaySeconds": 120}],
        })
        point = live.route("A", "X", **options)
        reference = self.city.route("A", "X", **options)
        self.assertAlmostEqual(point.duration_minutes, reference.duration_minutes + 2)
        for field in ("scannedDepartures", "relaxedStops"):
            self.assertIs(type(reference.value["diagnostics"][field]), int)
        matrix = live.matrix(["A"], ["X"], **options, include_journeys=True, include_geometry=True)
        cell = matrix.rows[0]
        self.assertAlmostEqual(point.duration_minutes, cell["durationMinutes"])
        report = cell["journey"]["diagnostics"]
        self.assertEqual(report["realtimeRouting"]["status"], "applied")
        self.assertTrue(report["routingDataProvenance"]["realtimeApplied"])
        self.assertEqual(self.city.route("A", "X", **options).duration_minutes, reference.duration_minutes)

    def test_live_switching_with_two_resident_workers(self) -> None:
        # Three callers contend for two workers. A scheduled request must
        # never inherit the cancellation or delay installed by another.
        with vigo.open(self.city.path) as city, patch.object(city, "_stream_limit", 2):
            stamp = int(dt.datetime.now(dt.timezone.utc).timestamp())
            trip = {"tripId": "T1", "startDate": "20260715"}
            delay = city.scenario("delay", live={"feedTimestamp": stamp, "tripUpdates": [
                {**trip, "delaySeconds": 120}]})
            cancel = city.scenario("cancel", live={"feedTimestamp": stamp, "tripUpdates": [
                {**trip, "scheduleRelationship": "CANCELED"}]})
            query = vigo.Route("A", "X", depart_at="07:55", service_date="2026-07-15",
                               max_walk_km=0.2, require_transit_ride=True)
            reference = city.run(query).duration_minutes
            self.assertIsNotNone(reference)
            for result in delay.run([query] * 6, workers=2):
                self.assertAlmostEqual(result.duration_minutes, reference + 2)
            with ThreadPoolExecutor(max_workers=3) as pool:
                states = [city, cancel, delay, delay, cancel, city] * 8
                for state, result in zip(states, pool.map(lambda item: item.run(query), states), strict=True):
                    if state is cancel:
                        self.assertEqual(result.status, "blocked")
                    else:
                        self.assertAlmostEqual(result.duration_minutes, reference + (2 if state is delay else 0))

    def test_matrix_pair_limit_and_recovery(self) -> None:
        options = {"service_date": "2026-07-15", "depart_at": "07:55", "require_transit_ride": True,
                   "max_walk_km": 0.2}
        # Endpoint IDs remain distinct even when the underlying stop repeats.
        matrix = self.city.matrix(["A"] * 400, ["B"] * 250, **options)
        rows = matrix.iter_rows()
        first = next(rows)
        self.assertEqual(first["status"], "ready")
        self.assertIs(type(first["departMinutes"]), int)
        self.assertEqual(sum(1 for _ in rows), 99999)
        with self.assertRaisesRegex(vigo.VigoError, "100000"):
            self.city.matrix(["A"] * 11, ["B"] * 9091, **options)
        self.assertEqual(self.city.matrix(["A"], ["B"], **options).rows[0]["status"], "ready")

    def test_street_matrix_respects_the_python_distance_limit(self) -> None:
        for mode in ("walk", "drive", "bike"):
            with self.subTest(mode=mode):
                options = {"service_date": "2026-07-15", "depart_at": "07:55", "mode": mode}
                small = self.city.matrix(["A"], ["B"], max_distance_km=0.1, **options)
                large = self.city.matrix(["A"], ["B"], max_distance_km=10, **options)
                self.assertEqual(small.rows[0]["status"], "blocked")
                self.assertEqual(large.rows[0]["status"], "ready")

    def test_conditional_booking_survives_route_and_matrix(self) -> None:
        inputs = Path(os.environ["VIGO_TEST_INPUTS"])
        gtfs = Path(self.temporary.name) / "booking.zip"
        with zipfile.ZipFile(inputs / "fixture.zip") as source, zipfile.ZipFile(gtfs, "w") as target:
            for name in source.namelist():
                if name in {"trips.txt", "stop_times.txt"}:
                    continue
                target.writestr(name, source.read(name))
            target.writestr("trips.txt", "route_id,service_id,trip_id,direction_id\nR1,WKD,BOOKED,0\n")
            target.writestr("stop_times.txt", "trip_id,arrival_time,departure_time,stop_id,stop_sequence,pickup_type,drop_off_type\n"
                            "BOOKED,08:00:00,08:00:00,A,1,2,1\nBOOKED,08:20:00,08:20:00,B,2,1,2\n")
        with vigo.build(Path(self.temporary.name) / "booking-city", gtfs=gtfs,
                        osm=inputs / "fixture.osm.pbf", runtime=self.city.runtime) as city:
            options = {"depart_at": "07:59", "service_date": "2026-07-15",
                       "require_transit_ride": True, "max_walk_km": 0}
            self.assertIsNone(city.route("A", "B", **options).duration_minutes)
            route = city.route("A", "B", flex={}, **options)
            matrix = city.matrix(["A"], ["B"], flex={}, include_journeys=True, **options)
            for journey in (route.value, matrix.rows[0]["journey"]):
                ride = next(leg for leg in journey["legs"] if leg["type"] == "ride")
                self.assertEqual(ride["flexEstimate"]["bookingStatus"], "required")
                self.assertEqual(ride["flexEstimate"]["assumption"], "published_timetable")
                self.assertEqual(ride["startMinutes"], 480)
                self.assertEqual(ride["endMinutes"], 500)

    def test_bike_route_matrix_and_reach_match_engine(self) -> None:
        for profile in ("fast", "balanced", "quiet"):
            with self.subTest(profile=profile):
                bike = {"profile": profile, "speedKph": 16, "maxLts": 4}
                options = {"mode": "bike", "bike": bike, "depart_at": "08:00", "service_date": "2026-07-15"}
                route = self.city.route("A", "B", **options)
                matrix = self.city.matrix(["A"], ["B"], **options)
                reach = self.city.reach("A", raster_size=48, extent_radius_km=2, **options)
                self.assertEqual(route.status, "ready")
                self.assertAlmostEqual(route.duration_minutes, matrix.rows[0]["durationMinutes"], places=3)
                for result in (route, matrix, reach):
                    self.assertEqual(result.query["mode"], "bike")
                request = {"origin": "A", "mode": "bike", "bike": bike, "time": "08:00", "serviceDate": "2026-07-15"}
                expected = _one_shot(self.city.runtime, self.city.path, "reach",
                                     {**request, "rasterSize": 48, "extentRadiusKm": 2}, [], 60)
                self.assertEqual(reach.value, expected["surface"])
        slow = self.city.route("A", "B", mode="bike", bike={"speedKph": 8},
                               depart_at="08:00", service_date="2026-07-15")
        self.assertGreater(slow.duration_minutes, route.duration_minutes)
        reverse = self.city.reach(destination="B", mode="bike", arrive_by="08:30",
                                  service_date="2026-07-15", raster_size=48, extent_radius_km=2)
        self.assertEqual(reverse.query["timePreference"], "arrive_by")
        self.assertEqual(len(reverse.value["values"]), 48 * 48)

    def test_monte_carlo_contract_and_ordinary_query_isolation(self) -> None:
        window = {"startMinutes": 480, "endMinutes": 483, "draws": 12, "seed": 42, "percentiles": [0, 50, 100]}
        options = {"service_date": "2026-07-15", "monte_carlo": window}
        baseline = self.city.matrix(["A"], ["B"], depart_at="08:00", service_date="2026-07-15")
        results = [self.city.route("A", "B", **options), self.city.matrix(["A"], ["B"], **options),
                   self.city.reach("A", raster_size=48, extent_radius_km=2, **options)]
        for result in results:
            self.assertTrue(result.is_distribution)
            self.assertEqual(result.status, "ready")
            self.assertEqual(result.percentiles, (0, 50, 100))
            self.assertEqual(result.sampling["sampleCount"], 3)
            self.assertFalse(result.sampling["stochastic"])
            expected = _one_shot(self.city.runtime, self.city.path, result.kind, result.query, [], 60)
            for key in ("schema", "status", "kind", "sampling", "layout", "percentiles", "durationsSeconds", "reachableSamples", "assumptions"):
                self.assertEqual(result.to_dict()[key], expected[key], key)
            self.assertEqual(result.to_dict()["meta"]["queryFingerprint"], expected["meta"]["queryFingerprint"])
            self.assertNotIn("time", result.query)
            self.assertNotIn("waypoints", result.query)
            self.assertTrue(list(result.iter_rows()))
            output = Path(self.temporary.name) / f"distribution-{result.kind}.json"
            result.export(output)
            self.assertEqual(json.loads(output.read_text()), result.to_dict())
            result.export(output.with_suffix(".csv"))
            self.assertGreater(output.with_suffix(".csv").stat().st_size, 100)
        repeated = self.city.matrix(["A"], ["B"], **options)
        change = results[1].compare(repeated)
        self.assertTrue(all(row["meanChangeMinutes"] in (0, None) and row["newlyReachableCells"] == 0
                            and row["noLongerReachableCells"] == 0 for row in change.value["percentiles"]))
        self.assertEqual(baseline.rows, self.city.matrix(["A"], ["B"], depart_at="08:00", service_date="2026-07-15").rows)
        # Native validation errors must also leave the ordinary timetable intact.
        with self.assertRaises(vigo.VigoError):
            self.city.matrix(["A"], ["B"], service_date="2026-07-15",
                             monte_carlo={**window, "accessibility": {"layers": [{"id": "jobs", "counts": [-1]}]}})
        self.assertEqual(baseline.rows, self.city.matrix(["A"], ["B"], depart_at="08:00", service_date="2026-07-15").rows)

    def test_frequency_distributions_and_planned_services(self) -> None:
        inputs = Path(os.environ["VIGO_TEST_INPUTS"])
        gtfs = Path(self.temporary.name) / "frequency.zip"
        with zipfile.ZipFile(inputs / "fixture.zip") as source, zipfile.ZipFile(gtfs, "w") as target:
            for name in source.namelist():
                if name != "frequencies.txt":
                    target.writestr(name, source.read(name))
            target.writestr("frequencies.txt", "trip_id,start_time,end_time,headway_secs,exact_times\nT1,08:00:00,09:00:00,600,0\n")
        with vigo.build(Path(self.temporary.name) / "frequency-city", gtfs=gtfs,
                        osm=inputs / "fixture.osm.pbf", street_modes="walk", runtime=self.city.runtime) as city:
            window = {"startMinutes": 480, "endMinutes": 483, "draws": 60, "seed": 42, "percentiles": [0, 50, 100],
                      "accessibility": {"layers": [{"id": "jobs", "counts": [2, 3]}], "cutoffsMinutes": [15, 60]}}
            options = {"service_date": "2026-07-15", "max_walk_km": 0.01, "require_transit_ride": True,
                       "horizon_minutes": 60, "monte_carlo": window}
            result = city.matrix(["A"], ["B", "X"], **options)
            # GTFS frequencies are fixed departures every headway: one sample
            # per departure minute, whatever the requested draws.
            self.assertFalse(result.sampling["stochastic"])
            self.assertEqual(result.sampling["sampleCount"], 3)
            self.assertEqual(result.accessibility["layers"][0]["id"], "jobs")
            self.assertTrue(any(value is None for row in result.value["durationsSeconds"] for value in row))
            self.assertEqual(result.value["durationsSeconds"], city.matrix(["A"], ["B", "X"], **options).value["durationsSeconds"])
            planned = city.scenario("Add service", services=[{
                "id": "planned", "stops": [{"stopId": "A"}, {"stopId": "X"}],
                "startMinutes": 480, "endMinutes": 540, "headwayMinutes": 5,
                "bidirectional": False, "segmentRuntimeMinutes": [3],
            }])
            changed = planned.matrix(["A"], ["B", "X"], **options)
            self.assertTrue(all(row[1] is not None for row in changed.value["durationsSeconds"]))
            self.assertEqual(changed.scenario_name, "Add service")
            self.assertEqual(result.value["durationsSeconds"], city.matrix(["A"], ["B", "X"], **options).value["durationsSeconds"])

    def test_parallel_batch_preserves_order_dates_and_full_journeys(self) -> None:
        queries = [vigo.Matrix({"a": "A"}, {"b": "B"}, include_journeys=True,
                               include_geometry=True, depart_at=clock, service_date=date)
                   for date in ("2026-07-15", "2026-07-18", "2026-07-15")
                   for clock in ("07:55", "08:05")]
        expected = self.city.run(queries)
        actual = list(self.city.iter_run(iter(queries), workers=2))
        for before, after in zip(expected, actual):
            self.assertEqual(before.rows, after.rows)
            self.assertEqual(before.query, after.query)
        self.assertEqual(len(actual), len(queries))
        self.assertLessEqual(len(self.city._streams), self.city._stream_limit)

    def test_route_alternatives_match_engine_and_preserve_details(self) -> None:
        def journey(value):
            # Compare itinerary content; process timing/cache diagnostics differ.
            return {key: item for key, item in value.items() if key != "diagnostics"} if value else value
        for ranking in ("pareto", "ranked"):
            with self.subTest(ranking=ranking):
                result = self.city.route("A", "B", depart_at="07:55", service_date="2026-07-15",
                                         alternatives=3, alternative_ranking=ranking,
                                         alternative_slack_minutes=20, max_walk_km=0.2)
                expected = _one_shot(self.city.runtime, self.city.path, "route", {
                    "origin": {"stopId": "A"}, "destination": {"stopId": "B"},
                    "time": "07:55", "serviceDate": "2026-07-15", "maxWalkKm": 0.2,
                    "alternatives": 3, "alternativeRanking": ranking, "alternativeSlackMinutes": 20,
                }, [], 60)
                self.assertEqual(journey(result.value), journey(expected["result"]))
                self.assertEqual(tuple(map(journey, result.choices)), tuple(map(journey, expected.get("choices", []))))
                self.assertEqual(result.alternative_search, expected["alternativeSearch"])
                self.assertEqual(result.alternative_search["ranking"], ranking)
                self.assertEqual(result.query["alternativeRanking"], ranking)
                self.assertEqual(result.query["alternatives"], 3)
                self.assertLessEqual(len(result.choices), 3)
                if result.choices:
                    original = result.choices
                    changed = result.choices
                    changed[0]["legs"] = []
                    self.assertEqual(result.choices, original)
        for options in ({"arrive_by": "09:00"}, {"mode": "walk"},
                        {"waypoints": ["C"]}, {"departure_window_minutes": 5}):
            self.assertFalse(self.city.supports(vigo.Route("A", "B", alternatives=1, **options)).supported)

    def test_dates_reuse_one_idle_engine_process(self) -> None:
        if self.city.runtime.capabilities.get("output", {}).get("requestServiceDate") is not True:
            self.skipTest("runtime does not advertise per-request service dates")
        self.city.close()
        process_ids = set()
        for date in ("2026-07-15", "2026-07-18", "2026-07-19", "2026-07-15"):
            route = self.city.route("A", "B", depart_at="07:55", service_date=date)
            self.assertEqual(route.query["serviceDate"], date)
            with vigo.open(self.city.path, runtime=self.city.runtime) as fresh:
                expected = fresh.route("A", "B", depart_at="07:55", service_date=date)
            self.assertEqual(route.status, expected.status)
            self.assertEqual(route.duration_minutes, expected.duration_minutes)
            process_ids.update(stream._process.pid for stream in self.city._streams.values())
        self.assertEqual(len(process_ids), 1)
        self.assertEqual(len(self.city._streams), 1)

    def test_analysis_tables_match_engine_journeys(self) -> None:
        options = {"depart_at": "07:55", "service_date": "2026-07-15", "max_walk_km": 0.2}
        route = self.city.route("A", "B", **options)
        matrix = self.city.matrix(["A"], ["B"], include_journeys=True, **options)
        for result in (route, matrix):
            summaries = list(result.iter_journeys())
            self.assertEqual(len(summaries), 1)
            self.assertTrue(summaries[0]["hasJourney"])
            legs = list(result.iter_legs())
            self.assertEqual(len(legs), summaries[0]["legCount"])
            self.assertTrue(legs)
            self.assertTrue(all("coordinates" not in leg for leg in legs))
            self.assertTrue(all(leg["cityRevisionId"] == self.city.revision_id for leg in legs))
            original = result.value if result.kind == "route" else result.rows[0]["journey"]
            self.assertEqual([leg.get("durationMinutes") for leg in legs],
                             [leg.get("durationMinutes") for leg in original["legs"]])

    def test_repeated_matrix_pairs_preserve_rows_and_journeys(self) -> None:
        for geometry in (False, True):
            with self.subTest(geometry=geometry):
                options = {"depart_at": "07:55", "service_date": "2026-07-15",
                           "max_walk_km": 0.2, "include_journeys": True,
                           "include_geometry": geometry}
                expected = self.city.matrix(["A"], ["B"], **options).rows[0]
                result = self.city.matrix({"a1": "A", "a2": "A"},
                                          {"b1": "B", "b2": "B"}, **options)
                rows = result.rows
                self.assertEqual(len(rows), 4)
                self.assertEqual([(row["originId"], row["destinationId"]) for row in rows],
                                 [("a1", "b1"), ("a1", "b2"), ("a2", "b1"), ("a2", "b2")])
                for row in rows:
                    self.assertEqual(row["durationMinutes"], expected["durationMinutes"])
                    self.assertEqual(row["journey"]["legs"], expected["journey"]["legs"])
                rows[0]["journey"]["legs"][0]["durationMinutes"] = -100
                self.assertNotEqual(rows[1]["journey"]["legs"][0]["durationMinutes"], -100)

    def test_route_matrix_parity_for_each_mode(self) -> None:
        for mode in ("transit", "walk", "drive"):
            with self.subTest(mode=mode):
                route = self.city.route(
                    "A",
                    "B",
                    mode=mode,
                    depart_at="07:55",
                    service_date="2026-07-15",
                    max_walk_km=0.2,
                )
                matrix = self.city.matrix(
                    {"a": "A"},
                    {"b": "B"},
                    mode=mode,
                    depart_at="07:55",
                    service_date="2026-07-15",
                    max_walk_km=0.2,
                )
                self.assertEqual(route.status, "ready")
                self.assertEqual(matrix.rows[0]["status"], "ready")
                self.assertAlmostEqual(
                    route.duration_minutes,
                    matrix.rows[0]["durationMinutes"],
                    delta=0.001,
                )
                for field in ("openMs", "computeMs", "endToEndMs"):
                    self.assertGreaterEqual(route.timing[field], 0)
                self.assertEqual(route.query["serviceDate"], "2026-07-15")

    def test_walking_matrix_journeys_match_walking_routes(self) -> None:
        options = {"depart_at": "07:55", "service_date": "2026-07-15"}
        origins = {"a": "A", "c": [-77.049, 38.9005]}
        destinations = {"b": "B", "d": [-77.031, 38.9095]}
        for geometry in (False, True):
            with self.subTest(geometry=geometry):
                query = vigo.Matrix(origins, destinations, mode="walk", include_journeys=True,
                                    include_geometry=geometry, **options)
                support = self.city.supports(query)
                self.assertTrue(support.supported, support)
                matrix = self.city.run(query)
                self.assertEqual(len(matrix.rows), 4)
                for row in matrix.rows:
                    route = self.city.route(origins[row["originId"]], destinations[row["destinationId"]],
                                            mode="walk", **options)
                    self.assertEqual(route.status, "ready")
                    self.assertEqual(row["status"], "ready")
                    journey = row["journey"]
                    self.assertAlmostEqual(row["durationMinutes"], route.duration_minutes, delta=0.001)
                    self.assertEqual([leg["type"] for leg in journey["legs"]], ["walk"])
                    summaries = list(matrix.iter_journeys())
                    self.assertTrue(all(summary["hasJourney"] for summary in summaries))
                    if geometry:
                        # Matrix draws the walk Route draws, along the same street
                        # path; its distance is the Matrix's own, the same within 1 mm,
                        # and it names coordinate endpoints by their caller IDs.
                        own = {"distanceKm", "fromName", "toName"}
                        for leg, expected in zip(journey["legs"], route.value["legs"], strict=True):
                            self.assertAlmostEqual(leg["distanceKm"], expected["distanceKm"], delta=1e-6)
                            self.assertEqual({key: value for key, value in leg.items() if key not in own},
                                             {key: value for key, value in expected.items() if key not in own})
                    else:
                        self.assertNotIn("coordinates", journey["legs"][0])

    def test_walking_reach_and_public_stop_references(self) -> None:
        options = {"service_date": "2026-07-15", "depart_at": "07:55", "max_walk_km": 0.2}
        matrix = self.city.matrix({"stop": {"id": "A"}}, {"stop": {"id": "B"}}, **options)
        reference = self.city.matrix("A", "B", **options)
        self.assertEqual(matrix.rows, reference.rows)
        for sampling in ("street", "cell-center"):
            result = self.city.reach("A", mode="walk", surface_sampling=sampling,
                                    include_street_edges=True, raster_size=48, extent_radius_km=2, **options)
            self.assertEqual(result.status, "ready")
            self.assertEqual(result.query["mode"], "walk")
            self.assertEqual(result.query["surfaceSampling"], sampling)
            self.assertTrue(result.query["includeStreetEdges"])
            self.assertEqual(len(result.value["values"]), 48 * 48)

    def test_decoder_preserves_complete_live_responses(self) -> None:
        from vigo._json import loads

        decoded = []

        def checked_loads(line):
            value = loads(line)
            decoded.append(value == json.loads(line))
            return value

        options = {"service_date": "2026-07-15", "depart_at": "07:55", "max_walk_km": 0.2}
        with patch("vigo.model.loads", checked_loads):
            self.city.route("A", "B", **options)
            self.city.matrix(["A"] * 1024, ["B"], **options)
            self.city.reach("A", extent_radius_km=2, **options)
        self.assertEqual(len(decoded), 3)
        self.assertTrue(all(decoded), "selected decoder changed a live Engine response")

    def test_resident_queries_match_one_shot_and_reuse_process(self) -> None:
        options = {"depart_at": "07:55", "service_date": "2026-07-15", "max_walk_km": 0.2}
        stream = None
        for mode, waypoints in (("transit", []), ("walk", []), ("drive", []), ("walk", ["X"])):
            with self.subTest(mode=mode, waypoints=waypoints):
                resident = self.city.route("A", "B", mode=mode, waypoints=waypoints, **options)
                current = next(s for s in self.city._streams.values() if s._request_date == "2026-07-15")
                if stream is not None:
                    self.assertIs(current, stream)
                stream = current
                one_shot = _one_shot(self.city.runtime, self.city.path, "route", {
                    "origin": "A", "destination": "B", "mode": mode, "waypoints": waypoints,
                    "requireTransitRide": False,
                }, ["--service-date=2026-07-15", "--time=07:55", "--max-walk=0.2"], 30)
                self.assertEqual(resident.status, one_shot["status"])
                for field in ("durationMinutes", "departMinutes", "arriveMinutes"):
                    self.assertEqual(resident.value[field], one_shot["result"][field])
                repeated = self.city.route("A", "B", mode=mode, waypoints=waypoints, **options)
                self.assertEqual(repeated.timing["openMs"], 0)
        # The first Reach opens the resident native runtime; the next reuses it.
        self.city.reach("A", raster_size=48, extent_radius_km=2, **options)
        resident = self.city.reach("A", raster_size=48, extent_radius_km=2, **options)
        one_shot = _one_shot(self.city.runtime, self.city.path, "reach", {
            "origin": "A", "rasterSize": 48, "extentRadiusKm": 2,
        }, ["--service-date=2026-07-15", "--time=07:55", "--max-walk=0.2"], 30)
        for field in ("values", "width", "height", "bounds", "schemaVersion"):
            self.assertEqual(resident.value[field], one_shot["surface"][field])
        self.assertEqual(resident.to_geojson(), one_shot["contours"])
        self.assertIs(next(s for s in self.city._streams.values() if s._request_date == "2026-07-15"), stream)
        self.assertEqual(resident.timing["openMs"], 0)

    def test_traffic_changes_drive_route_and_matrix_without_leaking(self) -> None:
        options = {"mode": "drive", "service_date": "2026-07-15", "depart_at": "07:55"}
        baseline = self.city.route("A", "B", **options)
        traffic = self.city.scenario("delay", traffic={
            "source": "public-fixture", "observedAt": dt.datetime.now(dt.timezone.utc).isoformat(),
            "ttlSeconds": 300, "observations": [{
                "fromCoordinate": [-77.05, 38.9], "toCoordinate": [-77.04, 38.905], "delayFactor": 10,
            }],
        })
        delayed = traffic.route("A", "B", **options)
        matrix = traffic.matrix({"a": "A"}, {"b": "B"}, **options)
        self.assertGreater(delayed.duration_minutes, baseline.duration_minutes)
        self.assertAlmostEqual(delayed.duration_minutes, matrix.rows[0]["durationMinutes"], delta=0.001)
        self.assertEqual(matrix.query["routingDataMode"], "realtime")
        self.assertEqual(self.city.route("A", "B", **options).duration_minutes, baseline.duration_minutes)
        for snapshot in ({}, {"observations": []}):
            invalid = self.city.scenario("invalid", traffic=snapshot)
            with self.assertRaises(vigo.VigoError):
                invalid.matrix({"a": "A"}, {"b": "B"}, **options)
            with self.assertRaises(vigo.VigoError):
                invalid.route("A", "B", **options)
        # A rejected request does not poison the resident process.
        self.assertEqual(self.city.route("A", "B", **options).duration_minutes, baseline.duration_minutes)

    def test_build_reports_actual_phases(self) -> None:
        output = self.build_progress.getvalue()
        for phase in ("[gtfs]", "[osm]", "Preparing street routing", "Preparing station access", "Saving City", "City built"):
            self.assertIn(phase, output)
        self.assertNotIn("100%", output)

    def test_waypoints_arrive_by_and_exports(self) -> None:
        route = self.city.route(
            "A",
            "B",
            waypoints=["X"],
            mode="walk",
            arrive_by="08:30",
            service_date="2026-07-15",
        )
        self.assertEqual(route.status, "ready")
        self.assertEqual(len(route.value["waypoints"]), 1)
        arrival = dt.datetime.fromisoformat(route.value.get("clockDate") or route.value.get("diagnostics", {}).get("clockDate") or route.query["serviceDate"]) + dt.timedelta(minutes=route.value["arriveMinutes"])
        self.assertEqual((arrival.date(), arrival.time()), (dt.date(2026, 7, 15), dt.time(8, 30)))
        exported = route.export(Path(self.temporary.name) / "route.geojson")
        self.assertGreater(len(json.loads(exported.read_text())["features"]), 0)
        matrix = self.city.matrix({"a": "A"}, {"b": "B"}, service_date="2026-07-15")
        self.assertIn(
            "durationMinutes",
            matrix.export(Path(self.temporary.name) / "matrix.csv").read_text(),
        )

    def test_transit_cache_control_is_forwarded_and_preserves_results(self) -> None:
        options = {"depart_at": "07:55", "service_date": "2026-07-15", "max_walk_km": 0.2}
        cached = self.city.route("A", "B", **options)
        uncached = self.city.route("A", "B", disable_cache=True, **options)
        self.assertEqual(cached.duration_minutes, uncached.duration_minutes)
        self.assertTrue(uncached.query["disableCache"])
        matrix = self.city.matrix({"a": "A"}, {"b": "B"}, disable_cache=True,
                                  include_journeys=True, include_geometry=True, **options)
        self.assertAlmostEqual(matrix.rows[0]["durationMinutes"], uncached.duration_minutes, delta=0.000501)

    def test_arrive_by_large_many_to_one_matrix(self) -> None:
        result = self.city.matrix(
            {f"point_{i}": "A" for i in range(1024)}, {"hub": "B"},
            arrive_by="08:30", service_date="2026-07-15", max_walk_km=0.2,
        )
        stream = next(s for s in self.city._streams.values() if s._request_date == "2026-07-15")
        point = self.city.route("A", "B", arrive_by="08:30", service_date="2026-07-15", max_walk_km=0.2)
        repeated = self.city.matrix({"a": "A"}, {"b": "B"}, depart_at="07:55", service_date="2026-07-15", max_walk_km=0.2)
        self.assertIs(next(s for s in self.city._streams.values() if s._request_date == "2026-07-15"), stream)
        self.assertEqual(repeated.timing["openMs"], 0)
        self.assertEqual(result.query["timePreference"], "arrive")
        self.assertEqual(len(result.rows), 1024)
        for row in result.rows:
            self.assertEqual(row["status"], "ready")
            self.assertAlmostEqual(row["departMinutes"], point.value["departMinutes"], delta=0.000501)
            self.assertEqual(row["arriveMinutes"], point.value["arriveMinutes"])
            arrival = dt.datetime.fromisoformat(point.value.get("clockDate") or point.value.get("diagnostics", {}).get("clockDate") or point.query["serviceDate"]) + dt.timedelta(minutes=row["arriveMinutes"])
            self.assertEqual((arrival.date(), arrival.time()), (dt.date(2026, 7, 15), dt.time(8, 30)))

    def test_transfer_caps_use_the_resident_runtime_in_both_directions(self) -> None:
        for time in ({"depart_at": "07:55"}, {"arrive_by": "08:30"}):
            for cap in (0, 1, None):
                options = {**time, "service_date": "2026-07-15", "max_walk_km": 0.2, "max_transfers": cap}
                route = self.city.route("A", "B", **options)
                matrix = self.city.matrix({"a": "A"}, {"b": "B"}, **options)
                self.assertEqual(route.status, matrix.rows[0]["status"])
                if route.status == "ready":
                    self.assertLessEqual(route.value["transfers"], cap if cap is not None else 31)
                    field = "departMinutes" if "arrive_by" in time else "arriveMinutes"
                    self.assertAlmostEqual(route.value[field], matrix.rows[0][field], delta=0.001)
                detailed = self.city.matrix({"a": "A"}, {"b": "B"}, include_journeys=True, **options)
                self.assertEqual(matrix.rows[0]["status"], detailed.rows[0]["status"])
                if route.status == "ready":
                    journey = detailed.rows[0]["journey"]
                    for field in ("departMinutes", "arriveMinutes", "walkMinutes", "transfers"):
                        self.assertAlmostEqual(route.value[field], journey[field], delta=0.003)
                    self.assertTrue(journey["legs"])

    def test_arrive_by_reach_gathers_toward_a_destination(self) -> None:
        options = {"service_date": "2026-07-15", "max_walk_km": 0.2, "raster_size": 48,
                   "extent_radius_km": 2, "cutoffs_minutes": (15, 30, 45)}
        query = vigo.Reach(destination="B", arrive_by="08:30", **options)
        support = self.city.supports(query)
        if not support.supported:
            self.assertEqual(support.reason, "arrive_by_reach")
            with self.assertRaises(vigo.UnsupportedQuery):
                self.city.run(query)
            self.skipTest("runtime does not advertise arrive-by Reach")
        for mode in ("transit", "walk"):
            with self.subTest(mode=mode):
                result = self.city.run(vigo.Reach(destination="B", arrive_by="08:30", mode=mode, **options))
                self.assertEqual(result.status, "ready")
                self.assertEqual(result.query["timePreference"], "arrive_by")
                self.assertNotIn("origin", result.query)
                self.assertEqual(len(result.value["values"]), 48 * 48)
                one_shot = _one_shot(self.city.runtime, self.city.path, "reach", {
                    "destination": "B", "timePreference": "arrive_by", "mode": mode,
                    "rasterSize": 48, "extentRadiusKm": 2, "cutoffsMinutes": [15, 30, 45],
                }, ["--service-date=2026-07-15", "--time=08:30", "--max-walk=0.2"], 30)
                for field in ("values", "width", "height", "bounds"):
                    self.assertEqual(result.value[field], one_shot["surface"][field])
        with self.assertRaises(vigo.InvalidQuery):
            self.city.reach("A", arrive_by="08:30", **options)

    def test_reach_replacement_and_compare(self) -> None:
        options = {
            "depart_at": "07:55",
            "service_date": "2026-07-15",
            "max_walk_km": 0.2,
            "raster_size": 48,
            "extent_radius_km": 2,
        }
        baseline = self.city.reach("A", **options)
        repeated = self.city.reach("A", **options)
        difference = vigo.compare(baseline, repeated)
        self.assertEqual(difference.value["meanChangeMinutes"], 0)
        self.assertGreater(difference.value["comparableCells"], 0)
        replacement = self.city.scenario(
            "Replace R1",
            services=[
                {
                    "operation": "replace",
                    # This fixture replaces the whole route with a frequency
                    # service; preserving source trips requires branch scope.
                    "scheduleMode": "frequency",
                    "sourceRouteId": "R1",
                    "stops": [
                        {"coordinate": [-77.05, 38.9]},
                        {"coordinate": [-77.03, 38.91]},
                    ],
                }
            ],
        ).reach("A", **options)
        self.assertTrue(
            any(
                route.endswith("R1")
                for route in replacement.query["scenario"]["excludedRouteIds"]
            )
        )
        self.assertEqual(replacement.to_geojson()["type"], "FeatureCollection")


if __name__ == "__main__":
    unittest.main()

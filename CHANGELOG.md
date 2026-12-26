# Version history

## 1.1.0 — 2026-12-25

[Release notes](docs/releases/1.1.0.md) · API 1.0 · City format 1 · Result schema 1

- Replace the original `build-5bca2e7c7b67` download. In that build, requests that follow each other without a pause, as in a Python loop or a file given to `vigo stream`, could run on without the index that skips useless rides. The corrected 1.1.0 build prepares it behind the first search that can use it. The answers are the same.
- The corrected build also no longer takes the departure time of a dated bicycle Matrix as the longest its rides may last. Shortly after midnight, that left out some rides that Route finds, and at other times it could make them far slower to compute.
- **Compact Cities.** A new City stores each stop pattern, each set of running times and each boarding rule once, and for every trip only its first departure. The timetable takes a fraction of the space and gives every departure back exactly. City format 1 is unchanged: earlier versions open these Cities and return the same answers, though their first request takes longer. A timetable that could not be given back exactly keeps the original table. Existing Cities keep working; build or import again for the smaller layout.
- **Compact bicycle networks.** A new City with bicycles stores each street once for both directions, and a node's walking link beside its coordinates. Earlier versions read the same network through views, though their first bicycle request on a City takes longer.
- **Faster first requests.** The engine reads compact departures straight from the file, without SQLite and without expanding them first. Beside the access context, a City carries a copy that is ready to read, so opening it no longer unpacks and parses the original.
- **Studio opens and switches faster.** Network loads a whole service day in one request instead of one per route, the overview reads only the trips it shows, opening a City no longer redraws its library picture, and a request no longer rereads the City's whole record.
- **Clearer Studio.** The City name in the header opens a list of Cities with their networks. A map button shows the whole network, journey or result again. Bus routes draw thinner than rail, and dark line colors are lightened on the dark map. A trip that nobody reports on shows its timetable without empty prediction columns. The bar over a route's map no longer covers the route.
- **Clearer vehicles on the map.** Each vehicle is a small circle in its line's color, clear of the lines beneath it. Close up, a small arrow beside it shows where it heads. A late or bunched vehicle has an amber or red ring, one waiting to start its trip is an open circle, and one with an old report fades. An edge keeps dark lines visible on the dark map and pale ones on the light map.
- **Walking Reach.** Analyze has a **Walk** mode. It walks as far as the time budget allows at the chosen speed, without transit. A Reach request with `mode: "walk"` and no `maxWalkKm` does the same in Studio's API.
- **Drag through a Reach.** The **Time budget** slider shows any earlier time of the Reach on the map at once, with a curve of the area by minute and the area and stops at the time shown. A place keeps its color while you drag. Nothing is computed again: an answer now holds the time of every place it shades. Clicking a place more than 8 km from the start gives its time too.
- Reach paints every time band at one strength, so the map matches its legend. The area in the panel and in exports now measures the land the map shades; before, it counted only cells that a street crosses. Cell counts are unchanged.
- A scenario based on a timetable that has since been replaced says so, and **Use current timetables** repairs it.

- Direct walking journeys round elapsed time once and preserve the requested departure or arrival. Matrix details use the same seconds as the matching cell. Legs on either side of a waypoint share one clock.
- A zero GTFS pathway time triggers a warning and uses the missing-time rules. Build rejects fractional seconds. A lift with zero horizontal length and no timing or distance evidence no longer allows an instant transfer.
- Exit gates keep their declared direction even when a feed marks them bidirectional. Build reports the conflict. Rebuild a City from its source feeds to apply the pathway fixes. Existing Cities retain their prepared connections.
- Departure windows search a sampled minute only when a journey found by the previous search can no longer be caught. `alternativeSearch.reusedSamples` counts the rest. The journeys are unchanged.
- Point, arrive-by and alternative routes and departure windows skip rides that cannot improve the journey, using a grouped index of the timetable built while the first requests run. The journeys are unchanged.
- Studio's Later departures and Earlier arrivals list the journeys that no other beats on departure, arrival, boardings and walking. One search covers the whole window, longer walks included, instead of one search per minute. A long window is searched in stretches, the latest first, which takes a fraction of the work of searching it at once. The engine offers the same choices as `windowChoices: "tradeoffs"`; `"supported"` and sampled windows are unchanged.
- An arrive-by journey shortly after midnight is found on the requested date when it leaves after midnight, without preparing the previous date's timetable. Its Result then states the requested date and its clocks instead of the previous date's.
- Arrive-by requests do not repeat a search that an earlier step of the same request made, and choices are put together without copying each finished journey.
- The checks that refuse a timetable or keep a second service day compare the memory it needs with the memory the process has left under its container and system limits. A small container no longer refuses a City that fits.
- Imports pack their tables, leave out two lookup indexes that repeat a table's columns, and store the shared transfer evidence once. Feeds imported in Studio get shorter IDs.
- Network finds a route's scheduled departures from its trips instead of a separate index of every departure, and looks each stop up once per refresh instead of rereading every trip.
- The first request on a City does less work. Rows of frequency-based trips are read beside the others instead of sending every trip through SQLite, stop names and stop patterns are recognized without hashing each one, and the index of long streets is built by counting. A service date on which most trips run is read from the timetable's pages in parallel.
- A window search keeps only as many partial journeys as fit in the memory that is left, stops at the request's deadline, and says so when it samples instead: `alternativeSearch.sampledBecause`.
- The HTTP service runs the request that has waited longest for its size, by what requests like it took before. A point route no longer waits behind detailed matrices. `Server-Timing` states the time to install a live snapshot apart from the queue, and several workers divide the room for inactive timetables.
- Matrix compares with walking before it builds a journey, and a departure window leaves out intermediate stops that the request does not want.
- A Matrix with journeys builds and writes each ride once, however many of its journeys take it, so a large detailed Matrix takes less processor time and memory. The street search that finds the stops within walking distance does less work as well. The answers are unchanged.
- A fixed size no longer decides which method answers a request. Matrix walks, bicycle tables, live updates, Reach and the timetable index each use one exact method for small and large requests. The answers are unchanged.
- The index that skips rides now also serves requests that allow more than three transfers.
- A dated bicycle route close to its distance limit finds its bounds on the streets it can still use. It no longer builds distance metrics for the whole City, which the first such request for each bicycle profile waited for and which stayed in memory.
- Walks from many places to many places share one pass over the street hierarchy for up to 16 starting places, so large walking tables take a fraction of the work.
- Freed memory is returned after an answer is sent, not before.
- Network's full-day schedules start the next route as soon as one is read, so a slow route holds up nothing else. An import that has no room to pack its tables keeps them as they are.
- The first request on a City opens its files in parallel and reads street files ahead of validation. This matters most when the files are not in the system's file cache.
- Long-lived processes use less memory: kernels on one street network share its hierarchy order, and walking transfers and search scratch take less space.
- Drive attachment keeps its street grid as compact edge lists, and the process returns the memory that preparation frees. Prepared Cities and their caches are unchanged and stay readable by earlier versions.
- Reach derives the streets it has reached from its node times instead of recording each one, so a request does less work and holds less memory. Results are unchanged.
- Studio opens a City with less work. Route patterns are now read in Rust, the route list and place names take fewer passes over the City's files, and local map tiles read each feature once.
- The local map draws the sea again where a street extract cut the coastline. The added closure is never drawn as shore, and a closure that would put roads under water is not used.
- Studio holds a loaded day's trips compactly, so its window uses less than half the memory it did in a large City. Switching between Network, Route, Analyze and Scenarios no longer rechecks every pair of route patterns.
- On macOS the Studio window starts with the VIGO mark, which opens Cities, and has its own minimize, full screen and close controls on the right. They stay in reach over a dialog.
- Studio no longer repeats timetable requests for a route that publishes no stop times. Opening such a route requested it without end, and one in a City made each return to Network load the whole day again. A retry now asks only for the routes that are missing.

## 1.0.6 — 2026-12-21

[Release notes](docs/releases/1.0.6.md) · API 1.0 · City format 1 · Result schema 1

- Replacement Python wheels run the Rust executable directly for Build, Route, Matrix and Reach. Existing 1.0.6 users can [reinstall the wheel](python/docs/releases/1.0.6.md).
- Transit queries in Python accept a supplied realtime snapshot and reuse it across Route, Matrix and Reach. Stale or unmatched Trip Updates no longer count as applied in route diagnostics.
- Matrix accepts up to 100,000 pairs in the Rust engine. Python street matrices honor `max_distance_km`.
- Single-City and shared-street endpoint builds now exclude closed elevator outlines and keep open elevator ways ([#114](https://github.com/hytangs/vigo/issues/114)). Public node verification also handles long mapped segments and missing ordinary node IDs consistently.
- Endpoint permission preserves conditional closures on private paths and gates. Rebuild from the original inputs to apply the updated street rules.
- Drive excludes blocked motor vehicle nodes and respects car-specific one-way tags. The PBF reader rejects missing node coordinates and overflowing deltas.
- Endpoint preparation reads and validates the street snapshot's coordinate columns without loading the full snapshot into a second buffer.
- Studio accepts a dropped PBF when adding streets and requires an explicit replacement for an existing network. The offline guide opens on Studio tasks and preserves the reading position when expanded.
- Studio validates replacement streets before switching and keeps the previous network on validation failure. Feed errors offer a way to check a GTFS ZIP in VTFS.
- Reach skips unused viewport grids on map requests and shares segment coordinates across grids.
- Timetable preparation detects missing service flags, blank identifiers, invalid stop coordinates and absent minimum times on type 2 transfers.
- Live trip updates reject out-of-order stops. Long trips can match stop IDs without rescanning the trip for every prediction.
- Studio compares Reach grids, counts cells and encodes display rasters in Rust.
- The routing accuracy suite checks departures and arrivals against an independent search, including unreachable pairs and boarding restrictions.

## 1.0.5 — 2026-12-19

[Release notes](docs/releases/1.0.5.md) · API 1.0 · City format 1 · Result schema 1

- Replace the original `build-c8fb410c9b24` download. The corrected 1.0.5 build respects road closures and distance limits in drive routes and matrices, reuses bicycle connectors and protects cached predictions.
- Repeated scheduled point queries can skip infeasible departures. Through riders can exit across a gap even when a new rider can board at that stop.
- Studio compares GTFS Realtime records, sends changed predictions to a worker holding the preceding publication, and checks the installed generation before accepting the route.
- Clock corrections repair departure order and affected through trips. Structural changes and expired predictions take the full validation path.
- A first transit query can overlap timetable preparation with City opening. Workers share static inputs across restarts, check street hierarchies in parallel and stream bicycle index writes.
- Studio groups VTFS actions under Timetables and imports edits as a copy. Studio and the guide improve contrast, keyboard access, control names and touch targets.

## 1.0.4 — 2026-12-17

[Release notes](docs/releases/1.0.4.md) · API 1.0 · City format 1 · Result schema 1

- Realtime routing applies predictions that it used to reject whole, so more trips run on their predicted times instead of their schedule:
  - A prediction for the platform or track a vehicle actually uses, a sibling of the scheduled stop, now names the scheduled call. Before, a stop that disagreed with the sequence rejected the whole trip.
  - A prediction whose stop sequence the trip does not have, as when a feed numbers a first stop 1 where the schedule starts higher, now names the trip's one call at that stop. Calls named either way must still follow the feed's order.
  - An early-running trip's unreported calls before its first prediction are omitted whether or not their scheduled times have passed. The vehicle is already beyond them, and keeping the schedule there would let a rider board a vehicle that has gone. Before, the trip was rejected until those times passed and was routed on its schedule.
  - A stop the feed leaves out between two predictions, such as a closed station the timetable still lists, no longer rejects the trip when the next prediction comes before the delay carried into it. The stop leaves that trip like a skipped call.
  - A call predicted only by its departure arrives no later than it leaves, so a vehicle recovering a delay at a stop no longer rejects the trip.
- Realtime routing runs trips that a feed adds to the schedule. A trip declared `ADDED` or `NEW` under a trip ID of its own rides on its reported calls when it names one route of its feed and known stops with increasing sequences and absolute times. Before, every added trip was counted unmatched or unsupported, so journeys could not use extra service. `meta.realtime.addedTrips` counts them, and their legs report `quality.schedule: "realtime"`.
- Feeds have no field for a vehicle that carries no passengers, so an added deadhead could otherwise be offered as a ride. A trip update with `nonRevenue: true` is left out of routing and counted in `meta.realtime.nonRevenueTrips`, not rejected. `vigo serve --realtime-poll` marks the trips whose IDs begin with a source's `nonRevenueTripIdPrefixes`. In Studio, enter the prefixes under **Non-revenue trip IDs start with** for each live feed; the **MBTA · Boston** quick setup fills in MBTA's.
- Studio journeys answer faster, and every response is unchanged. Studio reads a routing or street store's metadata again only after the store file or its write-ahead log changes, instead of opening the store on every route request.
- Journey windows skip the walking path they search only to drop transit choices no better than walking. A walk is never shorter than the straight line between the endpoints, so when every choice already beats that bound, the walk cannot remove one.
- Shared-service substitutions compare each candidate vehicle's ride line directly instead of building its whole journey first. Linked through trips are still built in full, as their rides split into physical parts.
- The `vigo` executable allocates memory with mimalloc, which builds and frees the many small values of a response faster than the platform allocators.
- Journey windows with ranked alternatives certify the requested minute once. The window's own search of that minute already certifies its journey, and the ranked search reads only that journey's arrival and boarding count, which a second certification always found again.
- A journey window whose journey arrives near the end of the search horizon searches its remaining minutes together, on the calling thread and the endpoint threads. Each minute is searched with its own workspace over the same timetable, and the window takes the results in minute order, so every answer is unchanged.
- Exact boarding rounds skip work that cannot change their result. A stop's labels are passed over when none is ready to board a vehicle in time or walks less than the rider already aboard. Each stop's reverse deadline corridor resumes its exit events where the previous round ended.
- Studio's scheduled route responses are now written by the `vigo` executable. Studio sends its presentation settings with the route request, and the runtime returns Studio's response body. Studio forwards that body without parsing the full Result or serializing the plans again, and the bytes are the same as before. Studio still measures the distance of each snapped endpoint connector itself, so those values keep JavaScript's rounding. Depart-now, live, wheelchair, scenario, waypoint and earlier-arrival requests, and arrive-by deadlines that search the previous service day, are presented by Studio as before.
- City builds write every number in the text they store as JavaScript does. When a number lies exactly halfway between its two shortest decimal forms, which is rare, the build now writes the even last digit, as Node does. It could write the odd one before. Studio's route responses use the same writer.
- A walking Matrix returns journeys. With `includeJourneys`, each reachable cell holds the walk a Route between the same points returns, with the cell's distance and duration; with `includeGeometry` as well, its line is the street path that distance measures. Each destination's street search is prepared once, and every origin then needs one short search and one path, on several threads, so drawing many walks to each destination takes a fraction of the time of a Route per pair. The CLI and Python accept walking Matrix journeys too, and both capability documents list `walk` in the Matrix `journeyModes`.
- Walking Matrices place their origins and destinations on the street network on several threads.
- A resident `vigo stream` or `serve` worker opens the bicycle and driving networks once its first request is answered or no request is waiting. Before, it prepared them the moment it opened, so a first request that arrived at once shared the cores with them and answered later. Transit and walking preparation start as before, and every answer is unchanged.
- Studio retries replacing a job, project or configuration file on Windows for a moment when another handle has it open, such as a status read of the same job. Before, an import could fail with `EPERM` while it saved its progress.
- Dependencies: Electron 45.7.0, MapLibre GL 6.22.0, @vitejs/plugin-react 6.3.1, lucide-react 1.91.0, @types/node 26.6.12, rusqlite 0.44.0, jsonschema 0.66.1, serde 1.0.230, chrono 0.4.46 and the napi crates (napi 3.17.0).

## 1.0.3 — 2026-12-15

[Release notes](docs/releases/1.0.3.md) · API 1.0 · City format 1 · Result schema 1

- Studio no longer loses a City's timetable when you add a GTFS feed to a City prepared from raw GTFS in one build. That timetable is a single combined file that Studio cannot recombine. Adding a feed beside it, recombining, or deleting another feed next to it is now refused before anything changes, and the message names the source ZIPs to import as separate feeds. Deleting the combined timetable or replacing the whole schedule still works. Either one renames the build's `network.json` to `network.built.json`, so the runtime, CLI and Python stop trusting a manifest that no longer describes the City's store.
- Deleting a source from a City prepared outside Studio no longer fails when the City has no job or artifact records.
- Cities can combine feeds whose agencies declare different timezones. The City's clock is the zone with the most service, and each date places every feed's service days on that clock under both zones' daylight-saving rules, so transfers between feeds stay exact. Request and Result times read the City clock. Flex windows and fares use each feed's own local time. A link such as `US/Eastern` and its zone `America/New_York` count as one zone, so Cities that earlier releases blocked only for such a link now route without a rebuild. One feed whose agencies declare different zones is still blocked, as GTFS requires one zone per feed. Readers from 1.0.2 and earlier open multi-zone Cities but read every feed on the City clock. See [Feed timezones](docs/reference/city-format.md#feed-timezones).
- Transit journeys no longer ride past a transfer and back. When the onward vehicle comes back through a stop the first vehicle already served, or a platform a transfer walk away, the rider now changes there and waits instead. This includes a bus that turns at its terminal and continues as another trip: the rider meets it on the way back instead of riding to the end of the line. The vehicles, departure, arrival and boardings stay the same, and every rule the search applies still holds: platform minimums, the requested buffer, forbidden transfers and pickup or drop-off restrictions. The walk between platforms must take less time than the ride it removes. Alternatives and journey windows choose among the changed journeys, so a journey that was listed only because riding out and back saved walking can give way to another. Previously the least-walking tie-break could send a rider one stop past a two-level station to change on a shared island platform and ride back.
- Matrices and Reach compute faster, and every answer is unchanged. Placing a coordinate on the street network finds the nearest node and street edge directly instead of ranking every street node within 160 m, and measures each edge from the same endpoint as before. Finding the stops within walking distance of a coordinate, and the walking path drawn to each destination of a journey matrix, stop their street search at the walking limit instead of climbing the whole street hierarchy. A destination with no stop in reach is checked against the public street network only when its nearest street is not part of it.
- Drive matrices compute faster, and every answer is unchanged. A drive matrix reports the distance along each destination's fastest route, which it found by searching and unpacking that route on its own. It now searches once from each origin for all of its destinations and adds up each shortcut's time and distance once per request, so routes that share streets share the work.
- Long arrays in a response, such as the journeys of a matrix row, are formatted and written as JSON on several threads, with the same bytes. Smaller responses are written as before.
- Journey matrices with geometry compute faster, and every answer is unchanged. Drawing each walk between a stop and an origin or destination takes a street path search, because a matrix keeps only its last endpoint search. Those searches now run together on several threads, 1,024 journeys at a time, before the journeys are written.

## 1.0.2 — 2026-12-14

[Release notes](docs/releases/1.0.2.md) · API 1.0 · City format 1 · Result schema 1

- Studio keeps your walking limit at each end of a transit journey. Under Journey settings → Preferences, enable More walking to compare faster options with up to 2.4 km at each end. Changing the limit turns this option off. Longer walk-only trips have a separate switch.
- Route accepts `includeIntermediateStops: false` to omit intermediate calls while retaining boarding and alighting stops, warnings and ranked choices.
- Ranked searches avoid copying ride details for geometry-free responses. Realtime installation avoids serializing the feed again to invalidate cached routes.
- Replacing a live snapshot now applies new predictions and cancellations even when the producer reuses its ID and generation. Invalid full-snapshot requests leave the installed feed intact. Queries reuse freshness checks until the next feed, record or alert clock boundary.
- Arrive-by searches process the latest usable boarding at each stop once and skip the part of each vehicle run beyond its last feasible exit. Interchanges and exits between linked segments remain eligible at the deadline.
- Point searches use the last possible destination exit to bound the timetable scan when the final ride must reach a destination stop directly. Walking searches skip reconstructing paths that are already over budget after accounting for distance rounding.
- Arrive-by searches reuse the reverse scan to restrict the forward boarding search to runs that can reach the deadline. The complete tied departure time remains eligible. Separate deadlines for alighting and walking to a transfer let the search skip unusable stops while staying aboard an eligible vehicle.
- Ranked searches compare vehicle chains before reconstructing their legs. The standalone selector ranks compact ride records and reads only the relevant parts of a through trip for display.
- Timetable preparation merges service days directly into their final column order. The departure scan reuses its ordering index to look up trip and stop sequence details, saving eight bytes per segment.
- Journey reconstruction preserves stop sequence numbers above 2,147,483,647. The scalar and scenario scans previously clipped those numbers when encoding exits between stops.
- Reach with `includeDisplaySurface: false` now omits `surface` entirely. Requested street edges and nodes accompany the remaining grid in `fullSurface`. The detailed stream and trace keep the original fields.
- Reach converts raster cells to seconds in place. Packed Matrix and detailed Reach arrays encode in blocks, and single-command JSON output uses a 64 KiB buffer even for large files.
- Service-date changes reuse compact timetable data in memory. Linked trips share stop and time columns with their through runs.
- City readers validate the street graph, pedestrian hierarchy and access profile before mapping them for on-demand reads.
- When a journey starts or ends exactly at a stop reached through a station link, the walk can now consist of the station link alone.
- The Node addon drops coordinate-timetable entry points and matrix helpers that nothing called, and the repository drops unused scripts and test fixtures.

## 1.0.1 — 2026-12-05

API 1.0, City format 1 and Result schema 1 keep their meanings. Cities built with 1.0.0 open without rebuilding, and every new request field is optional. Rebuild a wheelchair City only to get its `wheelchair_unknown_trips` report. The [release notes](docs/releases/1.0.1.md) summarize the changes.

- Studio can send a scenario and source timetable to VTFS for advanced edits, recognize a returning VTFS timetable, and import returned scenario edits as a separate copy.
- Public Route selects fixed-time alternatives before constructing their full itineraries. Departure windows defer itinerary details until selection. Ranked windows also reuse the first sample’s scalar search. Route profiles expose separate search and assembly timings.
- Warm point routes can skip tie certification when one boarding and the least possible endpoint walk already attain the optimum. When a scalar search establishes the arrival time and direct egress is required, the reverse certification search starts only from stops with a legal ride exit at that arrival. Equivalent service calendars and resolved realtime updates can reuse a prepared timetable.
- The HTTP server supports persistent HTTP/1.1 connections, negotiated gzip, and a configurable worker count. Public Matrix supports packed duration seconds. Transit Reach accepts `reachFormat: "stops"` to skip rasters and polygons.
- City preparation can overlap independent import stages and parallelize independent stop-transfer searches within its resource limits.

- The guide and the `AlternativeRanking` schema now say that `"alternativeRanking": "ranked"` puts less walking before fewer boardings at equal arrival, so a journey that walks less becomes the primary `journey`, even with one more boarding. The engine reference already said so. Routing is unchanged.
- Studio's schedule playback shows frequency-based GTFS trips (`frequencies.txt` with `exact_times=0`): one vehicle per headway departure, labelled as a frequency estimate with estimated arrivals. Their departures count in the timetable's trips and service span. Before, these trips were missing from playback and from the route timetable.
- Dependencies: Electron 45.3.2, MapLibre GL 6.18.0, pbf 5.2.1, PapaParse 5.7.1, Vite 8.3.8, Prettier 3.10.1, lucide-react 1.73.0, @electron/packager 20.3.1, rusqlite 0.43.0, jsonschema 0.63.2, ureq 3.5.2, syn 3.0.10 and the napi crates (napi 3.16.3). MapLibre now sanitizes attribution HTML with an allow list, so a basemap attribution keeps links and simple inline markup but loses any other element and its text.
- Desktop build tooling resolves `@electron/asar` 4.3.4, `glob` 14.0.7, `minimatch` 11.0.10 and `cross-spawn` 7.1.2, which clears the high and critical npm advisories. The `glob` and `minimatch` overrides are removed because ASAR's own ranges now include the patched versions. These packages only build the desktop app.
- An interrupted `vigo build` or `vigo build-scenarios` no longer leaves files behind or a copy of the old City. The build now compiles in a worker process. A termination signal, or the end of the VIGO process that started the build, waits for a City that is moving into place. If the new City is not yet published, the previous City is put back; if it is, the build finishes with exit 0. Once the worker has ended, `vigo build` removes what it left, including after the worker is killed outright, for example by the out-of-memory killer. Before, a signal during `--replace` could end the build with the new City published and a `.NAME.vigo-previous-*` copy beside it. Compiler threads could also recreate the unfinished build directory after it was removed, and an engine whose parent process ended stopped without removing its unfinished build. A failure while flushing the published City now also puts the previous City back. Leftover directories named without a host tag, which only builds before 1.0.0 wrote, are no longer recognised.
- Commands end quietly with exit 0 when the process reading their output goes away.
  - **`vigo stream`:** before, a response larger than 64 KiB printed a `city_unavailable` error ("The City could not be opened") and exited with status 2, although the City was fine.
  - **Other commands:** `--help`, `--version`, text output, `vigo health`, and the manifest that `vigo build` and `vigo build-scenarios` print after publishing, panicked with exit 101. A build then reported failure for a City it had published.
  - JSON output of single commands already ended quietly. A broken pipe while a build is still compiling still fails it.
- A drive whose fastest route is longer than `maxStreetKm` (50 km by default) searches for the fastest route within that distance. It computes its exact lower bounds faster: one sweep of the drive hierarchy per metric replaces two searches over the whole road network. Live speed changes reuse the base distance metric. A new set of closed roads prepares its own distance metric on first use. Routes are unchanged.
- Journey choices move their candidate journeys into the answer instead of copying them, and free each request's materialization cache on the background thread that frees answers. Answers are unchanged.
- A long dated Bicycle Route that the distance cap (`maxStreetKm`, 50 km by default) constrains no longer searches for minutes and then fails with "Dated movement search exceeded its label workspace". Such a ride is found by searching the movement graph, keeping every label that is faster, cheaper or shorter than the others. The search now settles labels in order of the least price they can end at, and stops at the cheapest ending.
  - That least price also charges each metre still to ride at several rates, less the same charge on the distance the cap still allows. Labels that cannot end within the cap are dropped.
  - Once a label cannot reach a timed road, turn or endpoint within the best price found, only its price and length matter.
  - A first pass compares labels without their clocks. If no label it set aside that way could have reached a timed road, turn or endpoint within its cheapest ride, that ride is the answer. Otherwise its price bounds an exact second pass.
  - Repeated wide-corridor requests can reuse static hierarchy sweeps with identical endpoint or timed-gate seeds. The current profile retains up to 16 MiB of these bounds.
  - The first such request for a bicycle profile can build five lower-bound metrics over the bicycle hierarchy: remaining distance, and price with four per-metre charges. Uniform edge prices omit the four redundant charges. Each keeps 8 bytes per hierarchy arc in memory.
- A realtime timetable is no longer rebuilt each time a record of an unchanged snapshot turns stale. Its key names the snapshot, not which records are still fresh. When records age, the view is served for up to 30 seconds more (`VIGO_REALTIME_GRACE_SECONDS`) and `vigo stream` refreshes it while waiting for the next line; `meta.realtime` reports `observedAt`, and `validityLagSeconds` with `refreshPending: true` when an answer used a view that is due for refresh. Before, an unchanged snapshot sent with every query rebuilt the realtime timetable whenever the clock crossed a record's 180-second limit.
- `vigo stream` installs live snapshots: a `realtimeInstall` line takes a GTFS-Realtime snapshot with a `generation` and `id`, derives its realtime view while the stream is idle, and realtime queries without `realtimeSnapshot` then use it. A query's `realtimeGeneration` is rejected unless that generation is installed. A host no longer has to send the whole snapshot with every query.
- A realtime snapshot with no fresh record and no alert is answered from the scheduled timetable, with the usual counts and `meta.realtime.view: "scheduled"`. Before, an empty or wholly stale snapshot built a full realtime timetable.
- Another date with the same service calendars, such as the same weekday a week later, reuses the scheduled timetable already prepared instead of building it again. Trip service dates in answers are the requested date's. Realtime timetables are still prepared per date. A date whose neighbouring service days differ, such as the day after a holiday, and a feed whose calendars change from week to week still prepare their own timetable.
- A realtime record whose `directionId` the timetable does not know (no `direction_id` in GTFS) is no longer counted invalid; it is applied when its trip and route match.
- Walk Reach without `maxWalkKm` walks as far as its largest cutoff allows at the walking speed. Before, it stopped at the 1.2 km transit access limit, so a 30-minute walk reached about 15 minutes' worth of streets.
- Route, Matrix and Reach accept `deadlineMs` (1–3,600,000). A long bicycle or driving label search that passes it stops with `deadline_exceeded`; the process keeps its City and caches for the next request. Other stages of a request do not check it.
- Reach accepts `includeDisplaySurface: false`, which omits the requested extent's surface, areas and contours and keeps the reached extent's `fullSurface`, `fullAreas` and `fullContours`.
- A wheelchair City reports `wheelchair_unknown_trips` in `validation.routingLimitations` when trips with an empty or 0 `wheelchair_accessible` are excluded, and the build warns when no trip is marked accessible, because such a City has no transit at all.
- The public routing gateway forwards a request only to the fixed action path it matched, never to the visitor's path text, and refuses an upstream path that would resolve on another host. Job and route errors in the local API carry the error's message without its stack trace; the stack goes to the server log.

## 1.0.0 — 2026-11-09

API 1.0, City format 1 and Result schema 1 keep their meanings, and compatible prepared Cities open without rebuilding. Some preparation fixes below apply only to Cities built with this release; the [release notes](docs/releases/1.0.0.md) say when to rebuild.

### Building Cities

- The engine builds Cities: `vigo build --gtfs … --osm … --output …` takes the compiler's options (`--gtfs-scope`, `--street-modes`, `--private-access`, `--wheelchair`, `--wheelchair-streets`, `--streets-from`, `--prepare-date`, `--replace`), prints the same `[gtfs]`, `[osm]`, `[transfers]` and `[city]` progress on standard error and the City manifest on standard output, and needs no Node or npm. The GTFS and OpenStreetMap compilers moved from JavaScript into the `vigo-gtfs` and `vigo-osm` crates.
- `vigo build-scenarios --spec … --output …` builds scenario collections in the engine. The compiler's `build` and `build-scenarios` run the engine's commands with the same arguments; Python's `vigo.build()` runs the engine executable shipped with its runtime; Studio's GTFS, OSM, wheelchair, stop-transfer and endpoint-access preparation run the same compiler. Staging, publication, recovery after a crash and signal cleanup are the engine's. Cities are unchanged: every table, metadata value, snapshot and hierarchy matches the JavaScript compiler's on the test fixtures, Boston and Washington, DC, and the published 0.5.0 reader opens them. Only the `streetStore.runtimeCompaction.bytesSaved` diagnostic in `network.json` can be a few MB higher, because the compiler no longer writes a temporary node table before compacting the street store. Distances reproduce Node's `Math` results bit for bit.
- Builds are faster. On one Apple M2 (8 cores, 16 GB) with the same local inputs, Boston (walking, driving and one prepared date) built in 48 s instead of 138 s, Boston with wheelchair routing in 42 s instead of 75 s, and Washington, DC (bus and rail feeds, one prepared date) in 100 s instead of 165 s. The single compiler process peaked at 1.8, 1.4 and 2.3 GiB resident memory, where the largest JavaScript compiler process peaked at 1.4, 1.3 and 1.8 GiB.
- GTFS and OSM compile at the same time when installed memory, free memory and load allow it.
- `--prepare-date` no longer fails a build whose feeds have frequency-based trips (`exact_times=0`); every runtime compiles those timetables when queried, and the build says so.
- `--streets-from` refuses a donor that is the City being replaced (under any path or alias), lies inside or around it, or keeps its street files there; before, `--replace` with such a donor published a City whose streets linked to themselves and deleted the previous copy. Publication now also checks that the new City's street links resolve before the previous copy is removed, and restores that copy if they do not.
- Ctrl-C or a termination signal removes an unfinished `vigo build`; internal compilers stop when the process that started them exits.

### Transit routing

- Route, Matrix and Reach answer transit with one exact connection scan. The stateful transfer search, which any frequency template or trip-scoped transfer rule switched a whole City to, is removed. Frequency templates (`exact_times=0`) depart every headway from each window's start, like `exact_times=1` windows; journeys no longer carry `headwayEstimate`. Stop-level transfer rules apply with GTFS specificity, a platform's own rule overriding its station's; route- and trip-scoped selectors are not applied. Monte Carlo samples phases only for a scenario's non-exact planned services.
- Express-to-local journeys stay on the express to a later shared platform also where the feed publishes a minimum connection time, when that platform's rule, minimum and the requested buffer still catch the same local train. Previously any published minimum kept the earlier interchange: in New York, MetroTech to Columbia changed from the 2 or 3 to the 1 at 72 St instead of 96 St, whose 3-minute minimum the connection meets. Arrival, boardings and walking are unchanged.
- A window journey with shared-leg alternatives and an automatically wider walking limit no longer fails with "Selected access witness is missing", and no longer loses its substitutions. A journey whose final ride gave way to a longer walk was found with the wider limit's endpoint evidence, but its interchanges and shared legs were rebuilt with the ordinary one, which does not list the stop that walk leaves from. Both now use the evidence the journey was found with. Should a substitution still not rebuild, it is counted in `sharedLegAlternatives.omitted` rather than dropped silently, and the next departure of its route is still considered.
- Take a later connecting service when it catches the same onward departure; remove return-loop detours before onward connections.
- Board looping vehicles on their last pass and drop alternatives that stay aboard through a turnaround only to return to their own corridor. Forward in-seat continuations are unchanged.
- Preserve certified boardings at interchanges with transfer rules or minimum connection times, so waiting for a later pass cannot create an invalid transfer.
- Keep stay-aboard journeys when leaving and reboarding on the return pass would violate the requested transfer buffer or drop-off restrictions.
- Keep route-distinct Pareto alternatives within the arrival slack, and merge journeys on one vehicle chain in both rankings.
- Keep the native alternatives API's Pareto frontier and ranked limits separate from the expanded candidate pool used by Route.
- Offer wider-walk ("More walking") choices only when they arrive at least a minute before every ordinary choice.
- Replace a short final ride, and its wait, with walking the rest of the way when that arrives at least a minute sooner within the wider-walk budget.
- Add a new stop to the end of a journey (A, B, then C) instead of before the destination.
- Share destination bounds in full depart-at searches and prune unreachable prefixes in full arrive-by searches. Reuse equivalent reverse-window samples while preserving service-date boundaries.
- Stop the one-to-many Matrix scan once no later departure can improve any target, preserving arrival results.
- Transit matrices with many destinations from one origin, or many origins to one arrive-by destination, look up their endpoints through a per-stop index and update the scan's stopping time only when the latest endpoint improves. Answers are unchanged; such matrices compute faster.
- Return one walk leg for each continuous walk. Station pathway and street pieces become `components`; waits, rides and waypoints still separate legs.
- Keep a continuous street-to-station walk in one leg even when station geometry is missing; omit incomplete lines and preserve shared-service leg references after merging.
- Execute Route, Matrix and Reach in Rust, including all-day accessibility.
- Add the versioned alternatives policy for thin API clients, shared-service information and explicit walking limits.
- The alternatives policy offers the latest departure that still makes the earliest arrival, and ranks equal arrivals by time spent travelling.
- Extend GTFS transfer and station-access handling with capability and limitation reporting.

### Bicycle

- Route, Matrix and Reach share a bicycle contraction hierarchy that enforces timed roads, turns and endpoint access. Walking connectors use the pedestrian hierarchy. Source-bound local indexes keep only the upward hierarchy and shortcut witnesses and rebuild exact weights on open; existing Cities remain readable. Reach bounds each cell's walking search with one relaxed hierarchy sweep.
- Add optional bicycle Route and Matrix, with balanced, quiet and fast preferences, separate preference cost and ETA, bicycle access/contraflow, surfaces, mapped incline, dismount legs, and node/via-way turn restrictions.
- Load one bicycle graph only on demand. Retain the existing City format and omit bike data from CLI builds unless selected. Studio OSM imports include bike streets.
- Expose Bike in Studio and generated public types; report cycling time separately from transit riding and waiting.
- Add synthetic bicycle regressions and extend the historical-reader gate to a City containing optional bike tables. Leading-engine parity is not established by these checks.
- Bicycle Route answers a ride whose straight-line distance already exceeds the distance cap without a search. Intercity requests beyond the default 50 km cap could search for minutes, and an arrive-by one could fail with "Dated movement search exceeded its label workspace"; they now return no path after attaching their endpoints. A ride exactly at the cap is no longer rejected by floating-point summation.
- Bicycle Route and Reach no longer fail with "Temporal contraction exceeded its path workspace" around timed roads and turns. One cell whose only access is timed, such as a parkway that is one-way during the morning rush, previously raised the price ceiling of every cell to the whole cutoff, so hundreds of dated movements entered the exact search. Such cells are now bounded by a legal earliest arrival, or for arrival queries a legal latest departure, or proved unreachable when no legal movement reaches them in time. A second legal path search keyed on price tightens these ceilings for preferences such as Quiet. Point routes bound a relaxed path that must wait for a road to reopen the same way. Corridors too wide to customize, or profiles that outgrow their workspace, resolve dated movements by searching the movement graph directly instead of failing. Answers are unchanged.
- Bicycle walking connectors keep one walking metric for both directions plus the few arcs where one-way links make them differ, instead of a second full copy, so the bicycle hierarchy uses less memory. Answers are bit-identical.
- Load bicycle walking identities without an external SQLite sort, retaining coordinate and duplicate-identity validation for dense and sparse links.
- Load the bicycle graph without an on-disk sort, about halving cold load time with identical answers.

### Streets and driving

- National Cities such as Switzerland build with driving. Driving preparation counted the shared pedestrian nodes against an 8 million vertex limit, so Switzerland's 16.3 million vertices failed after the full street import with "node_budget"; the limit is now 40 million, and an exceeded limit names its counts, the `VIGO_DRIVE_ACCELERATOR_MAX_NODES`/`_EDGES` variables and `--street-modes walk`.
- Start constrained drives from the feasible shortest path with exact remaining bounds. Long limits no longer search for seconds and report a false `not_found`; short limits keep their earlier speed.
- Retain valid OSM segments longer than 10 km in walking, driving and bicycle imports. Bound road-index duplication without adding graph nodes or changing exact endpoint projections; reject invalid geographic coordinates explicitly.
- Exclude closed elevator footprints from horizontal street snapping; preserve open inclined-elevator ways.
- Drive Reach reads each grid cell's least time from the one shared road search instead of unpacking every cell's path for a distance it does not show, and a drive Matrix with more origins than destinations, such as arrive-by Reach, searches once from each destination. Results are unchanged and both directions answer several times faster.

### Scenarios and planned service

- Planned frequency trips follow GTFS stop times: a vehicle arrives, dwells, then departs, so riders alight before the dwell, and it no longer dwells at its last stop. Boarding times are unchanged; alighting is earlier by up to one dwell (0.35 minutes by default).
- Planned frequency service runs on every service day, as scheduled service does. The previous day's runs that are still running after midnight (a 05:00–25:00 line still runs at 00:30, and its 23:50 run still serves its later stops) and the next day's first runs are part of a query's timetable wherever its clock reaches them. Adjacent days never run one departure twice. Route and Reach expand the same whole-second windows.
- A `replace` service with `scheduledTrips` removes every instance of its original trips from the active timetable and names only trips active on the service date. Previously it removed only the first matching trip, which a timetable holding an adjacent service day could make the wrong instance. A trip or route replaced by two services is rejected.
- A kept trip in `scheduledTrips` can name its service day with `serviceDayOffset`. Studio and the compiler now also keep the previous day's trips that run past midnight when a branch is edited with its departures kept; previously the edit removed that branch's after-midnight service from early-morning queries.
- `scheduledTrips` entries reject unknown fields, as every other scenario object does, so a misspelled field no longer runs a trip on the wrong day.
- Scenario exclusions are resolved in one pass over the timetable rather than once per excluded ID; arrive-by Reach now rejects a non-array exclusion as depart-at Reach does. Deriving a scenario timetable reads each trip's canceled spans directly instead of scanning every span for every trip.
- Connect planned scenario Flex zones to Route and Reach, including arrive-by, service hours, transit interchanges and walking to a pickup instead of taking an unnecessary short bus ride.
- Reuse Reach street surfaces and baseline/scenario work in both directions, with request-specific limits and retained result parity checks.
- Reach's street walk drops a walking label as soon as an earlier label at the same street node can walk at least as far as the later one has time left, even if the earlier one has walked farther. Every continuation adds the same time and distance to both, so the later label can never improve the surface. Surfaces are unchanged; Reach computes faster, most where walk and time limits are both tight.
- Add opt-in Monte Carlo Route, Matrix and Reach through the native engine, Node CLI and Python, with seeded frequency schedules, unreachable-inclusive percentiles, planned timetables and optional accessibility indicators.
- Allocate sampling, phasing and fixed-grid bounds only when used, and keep sampling work outside the ordinary transit scan.

### GTFS Flex

- Search GTFS Flex and fixed service together: Flex access and egress are time-dependent endpoints of one timetable scan, on either or both ends, departing or arriving by.
- Serve deviated routes through their fixed calls on schedule, and price continuous stopping once per shared shape pattern.

### Wheelchair

- Wheelchair Cities reach accessible platforms of stations without declared entrances from the street. Their platforms' own or inherited `wheelchair_boarding=1` is GTFS evidence of an accessible path from outside. Previously every platform with a parent station needed a declared entrance, which cut off accessible stations in feeds that publish no entrances for them, such as many MBTA commuter rail stations and surface Green Line stops. Stations that declare entrances still use only accessible entrances and paths. The City format and access policy identity are unchanged; prepare wheelchair Cities again to apply this.
- Wheelchair streets keep ways tagged `wheelchair=yes` whose `incline` is `up`, `down` or `yes`, such as mapped ramps and accessible footbridges. These values give a direction without a grade, and the explicit tag vouches for the slope; previously such ways were dropped, which could force long detours. Without `wheelchair=yes` they remain excluded, as do steep or malformed inclines and inclines above 8.3%. Prepare wheelchair Cities again to apply this.
- Connect wheelchair station paths through accessible fare gates and dimensioned same-level walkways. Retain stairs, slope, width and explicit-access exclusions, and report the cost assumptions in results.
- Prepare wheelchair Cities with inferred step-free street evidence by default; `--wheelchair-streets verified` keeps the `wheelchair=yes`-only rule. Results report `accessibility.streetEvidence`.
- Apply the wheelchair City's expanded-walking policy even when a request inherits its profile without an explicit wheelchair flag.
- Describe unknown street tags and `wheelchair=yes` overrides accurately in inferred wheelchair City's limitations.

### Realtime

- Depart now and the warmed realtime view use GTFS service time on daylight-saving days, including the repeated fall-back hour.

### Runtime and memory

- A single-City `stream` or `serve` worker prepares in the background as soon as it opens: today's timetable on a second view of the City, the pedestrian hierarchy while no request is waiting, the driving network and the bicycle hierarchy. A first request waits only for the part it needs that is still preparing, and answers are unchanged. Prepared modes stay resident; `VIGO_PREPARE` (`all`, `none` or a list of modes) limits it. Bicycle caches remove temporary files that an interrupted process left for over an hour.
- Without `VIGO_TIMETABLE_CACHE_BYTES`, a standalone City's inactive-timetable budget grows to twice the size of a prepared view it retires, up to 1/16 of detected memory. Large Cities such as New York keep their other service day or clock, so arrive-by windows near the start of the day no longer prepare a timetable on every switch.
- A single-City `vigo stream` frees its street search scratch after 30 seconds without a request (`VIGO_IDLE_RELEASE_MS`); on Linux with glibc the pages return to the system. The next query allocates it again.
- One-shot CLI commands exit after writing their answer without first freeing the City's memory piece by piece.
- Reach rasterizes large street surfaces on up to four threads; each cell keeps the same minimum duration.
- Departure windows (Studio's Later departures) rank candidate journeys without copying their lines, intermediate stops, endpoint details and descriptive trip fields; only the returned choices carry them. The wider-walking search's shared services are searched only for the choices that survive merging with the preferred walking limit. Answers are unchanged.
- Arrive-by windows reuse a recent identical walking path instead of searching it again at every sampled deadline. Scheduled arrive-by windows, and departure windows whose samples share one timetable, search shared services only for the choices they finally return; other windows, for the choices each sample keeps. `disableCache` still searches every path. Answers are unchanged.
- Run only the head query against a City's process, so a cancelled queued query never runs.
- Flush a finished City before publishing it and keep the old City until the new one is on disk. The next build or Node CLI query restores or finishes an interrupted replacement; signals remove unpublished builds.
- Add bounded Node CLI stream workers with ordered output and resource caps.
- Restore lightweight timed-leg Matrix journeys without per-cell Studio metadata; retain full metadata and geometry on request. Reuse unique native Matrix journeys across the internal transport.

- `vigo serve`: a client that closes its connection cancels its query, removed while queued and its worker replaced while running, as `DELETE /v1/requests/{id}` does. Four connections beyond `--max-connections` stay open to health, readiness, status and cancellation while data requests saturate the service. A worker result counts against the 128 MiB response budget while it is read, so a large result never exceeds it.
- A `vigo serve` worker or `vigo stream` process ends as soon as its input closes with no request outstanding, even while it is still preparing the City, so a killed server or Node parent no longer leaves it running with the City's files open; on Windows the server also binds its workers to its own lifetime with a Job Object, so terminating the server ends them and the City can be removed.
- `scripts/stress-http.py` measures a service at a fixed, open-loop arrival rate, counting arrivals it could not send, overloads and timeouts with their latency from scheduled arrival.

### Studio

- Studio: when a branch that keeps its departures is extended past its last stop or before its first, riders can board or alight at the former terminus. Previously the extension could not be reached from it.
- Studio: an edit that keeps a branch's departures divides each trip's running time between kept stops along the published shape or traced road path, as its supplied runtimes describe, rather than by straight-line distance.
- Constrain Studio address suggestions to the selected City’s prepared street or timetable coverage, including after switching Cities and replacing data.
- Studio restores the offline default basemap, contacts a geocoder only once online maps are chosen, and loads secondary views on first use.
- Keep the route line view clear of the floating sidebar. Let its header and vehicle labels wrap in smaller windows without covering directions or stops.
- Rank Studio's earliest-arrival choices by arrival time, then journey duration. Display time before leaving separately from travel time.
- Studio turns walks between nearby stops on by default.
- Keep keyboard focus in Studio search while moving through results, and announce an empty search outside the listbox.
- Studio's drive and bicycle Reach evaluate everything their time budget can reach, at the fastest possible road or cycling speed, instead of a fixed square of 40 km (drive) or 8 km (bicycle) that cut off longer budgets. Long budgets use larger grid cells; the settings state the cell size and extent.
- Studio prepares wheelchair routing by default: once a single-timetable City's GTFS and OSM imports finish, it builds the profile in the background, and an interrupted preparation starts again when the City is next opened. While Route is open, the prepared profile stays loaded beside the ordinary City, so switching wheelchair routing on or off is immediate. A rebuild no longer keeps a copy of the replaced profile, and interrupted staging folders are removed.
- Studio leases the wheelchair City that answers wheelchair routes, and releasing it no longer fails when that profile was rebuilt or removed.
- Studio's routing workers open with only the timetable prepared and load walking, driving and cycling when one is first selected, as before background preparation. Each worker no longer holds the bicycle hierarchy and street networks for modes nobody has asked for. `VIGO_PREPARE` still overrides this.
- Studio's full-day vehicle schedules start once a feed's timetable store is ready, instead of failing every route while a City is still importing and waiting for a retry. A failed load names its first error.

### Public route planner

- Public route planner: local SQLite address index on a worker thread, an offline edge page, immutable hashed assets with ETag revalidation, a security-policy header and per-IP read limits.

### Python

- Complete Python Bike Route, Matrix and Reach, bike-enabled builds, distribution exports and marginal-percentile comparisons. Preserve existing defaults and require runtime capabilities for new features.
- Release the engine and the Python package from one workflow and one `v<VERSION>` tag.

### Dependencies, release and documentation

- Update the dependency sets together and replace the unmaintained bincode crate with its maintained GroveDB fork, preserving the prepared-profile encoding.
- Update Studio to Electron 44.9.3 and refresh Undici to 7.30.1 for their security fixes.
- Refresh generated Flex request schemas, desktop journey accessibility checks and corpus expectations. Run Linux desktop checks with a virtual display and await fixture shutdown before Windows cleanup.
- Clarify the README’s historical transit benchmark boundary and link the live route planner.

Earlier release records remain in Git history and the archived GitHub releases.

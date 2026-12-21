// Studio Reach asks the native runtime for each surface it composes: the
// reference and scenario ranges, and the preliminary walking preview. This
// module translates those requests to the public Reach request (planned
// services are compiled and run natively) and returns the native surfaces in
// the packed form Studio's Reach composition reads.

const rasterSchema = 'vigo.street.network-raster.v1'

export function nativePoint(point) {
  return Object.fromEntries(['stopId', 'coordinate', 'id', 'name', 'label', 'source']
    .filter(key => point?.[key] !== undefined).map(key => [key, point[key]]))
}

const plannedServiceFields = ['id', 'name', 'stops', 'scheduleMode', 'scheduledTrips', 'bidirectional',
  'averageSpeedKph', 'dwellMinutes', 'timeModel', 'addedStopDwellMinutes', 'startMinutes', 'endMinutes',
  'headwayMinutes', 'segmentDistancesKm', 'segmentRuntimeMinutes', 'exactTimes', 'phaseFrom', 'timetables', 'timing']

/**
 * A Studio service as a public planned service. Studio has already resolved
 * which original trips a replacement removes (its branch, or the whole route)
 * into the scenario's excluded trips and routes, so every service is added.
 */
export function plannedService(service) {
  return {
    ...Object.fromEntries(plannedServiceFields.filter(key => service[key] !== undefined).map(key => [key, service[key]])),
    operation: 'add',
    stops: service.stops.map(stop => Object.fromEntries(['id', 'stopId', 'coordinate', 'label', 'source', 'editStatus']
      .filter(key => stop[key] !== undefined).map(key => [key, stop[key]]))),
  }
}

/**
 * The public Reach request for one Studio range (`baseline-range`,
 * `scenario-range`). An arrive-by range names a destination and reads its
 * clock as the arrival deadline.
 */
export function nativeReachRangeRequest(range, { sourceScopes } = {}) {
  const arriveBy = range.timePreference === 'arrive'
  const surface = range.surface ?? {}
  const width = Number(surface.width)
  if (!Number.isInteger(width) || width !== Number(surface.height)) {
    throw Object.assign(new Error('Reach surfaces use a square raster.'), { statusCode: 400 })
  }
  const services = range.scenarioServices ?? []
  const flexZones = range.scenarioFlexZones ?? []
  const changed = flexZones.length || services.length || range.excludedRouteIds?.length || range.excludedTripIds?.length
  return {
    kind: 'reach',
    // Studio draws its own areas from the surface and reads typed arrays.
    reachFormat: 'surface',
    ...(range.monteCarlo ? { monteCarlo: range.monteCarlo } : { arrayEncoding: 'base64' }),
    mode: range.mode ?? 'transit',
    ...(range.mode === 'bike' ? {bike:range.bike} : {}),
    surfaceSampling: range.surfaceSampling ?? 'street',
    // One request form for both directions, as the CLI and Python send it.
    timePreference: arriveBy ? 'arrive_by' : 'depart_at',
    ...(arriveBy ? { destination: nativePoint(range.destination) } : { origin: nativePoint(range.origin) }),
    serviceDate: range.serviceDate,
    ...(range.monteCarlo ? {} : { timeMinutes: Number(range.departMinutes) }),
    maxWalkKm: range.maxWalkKm,
    ...(range.maxTransfers !== undefined ? { maxTransfers: range.maxTransfers } : {}),
    walkSpeedKph: range.walkSpeedKph,
    cutoffsMinutes: [Number(range.cutoffMinutes)],
    rasterSize: width,
    bounds: surface.bounds,
    includeStreetEdges: surface.includeEdges === true,
    includeNodes: false,
    // Elapsed walking costs grow in either direction. The native cache checks
    // direction, limits and every seed before reusing the reference surface.
    ...(!range.monteCarlo && (range.mode ?? 'transit') === 'transit' && range.stage === 'baseline-range' && range.retainSurface !== false ? { surfaceReuse: 'baseline' }
      : !range.monteCarlo && (range.mode ?? 'transit') === 'transit' && range.stage === 'scenario-range' ? { surfaceReuse: 'scenario' } : {}),
    ...((range.mode ?? 'transit') === 'transit' ? {
      routingDataMode: 'scheduled',
      requireCompleteServiceCoverage: true,
      ...(sourceScopes ? { sourceScopes } : {}),
    } : {}),
    ...(changed ? { scenario: {
      ...(flexZones.length ? { flexZones } : {}),
      excludedRouteIds: range.excludedRouteIds ?? [],
      excludedTripIds: range.excludedTripIds ?? [],
      ...(services.length ? { services: services.map(plannedService) } : {}),
    } } : {}),
  }
}

/** The preliminary walking preview: the street surface around the Reach place. */
export function nativePreliminaryRequest(surface, place, serviceDate, departMinutes) {
  const point = { coordinate: surface.seeds?.[0]?.coordinate ?? place.coordinate }
  return {
    kind: 'reach',
    reachFormat: 'surface',
    arrayEncoding: 'base64',
    mode: 'walk',
    surfaceSampling: 'street',
    // Walking to a destination follows one-way paths in their direction.
    ...(surface.timePreference === 'arrive' ? { timePreference: 'arrive_by', destination: point } : { timePreference: 'depart_at', origin: point }),
    serviceDate,
    timeMinutes: Number(departMinutes),
    maxWalkKm: surface.maxWalkKm,
    walkSpeedKph: surface.walkSpeedKph,
    cutoffsMinutes: [Number(surface.maximumDurationMinutes)],
    rasterSize: Number(surface.width),
    bounds: surface.bounds,
    includeStreetEdges: surface.includeEdges === true,
    includeNodes: false,
  }
}

// JSON cannot carry Infinity: an unreached cell arrives as null.
function typedArray(values = [], Type = Float64Array) {
  const typed = new Type(values.length)
  for (let index = 0; index < values.length; index += 1) {
    const value = values[index]
    typed[index] = value === null ? Infinity : value
  }
  return typed
}

// Reuse aligned decoded bytes. The grid is read-only during composition.
function minutesArray(values) {
  if (typeof values !== 'string') return typedArray(values ?? [])
  const bytes = Buffer.from(values, 'base64')
  if (bytes.byteLength % 8) throw new Error('Incomplete native Reach raster')
  if (bytes.byteOffset % 8) return new Float64Array(bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength))
  return new Float64Array(bytes.buffer, bytes.byteOffset, bytes.byteLength / 8)
}

function packed(values, Type) {
  if (typeof values === 'string') return values
  const typed = typedArray(values ?? [], Type)
  return Buffer.from(typed.buffer, typed.byteOffset, typed.byteLength).toString('base64')
}

/** Native street edges in Studio's packed edge bundle. */
function edgeBundle(edges) {
  if (!edges || edges.schemaVersion !== 'vigo.standalone.street-edges.v2') return null
  return {
    schemaVersion: 'vigo.street.edge-bundle.v2',
    encoding: 'indexed-f64-le',
    count: Number(edges.count ?? edges.edgeIds?.length ?? 0),
    nodeCount: Number(edges.nodeCount ?? (edges.nodes?.length ?? 0) / 2),
    nodes: packed(edges.nodes, Float64Array),
    endpoints: packed(edges.endpoints, Uint32Array),
    edgeIds: packed(edges.edgeIds, Uint32Array),
    durationMinutes: packed(edges.durationMinutes, Float64Array),
    fromDurationMinutes: packed(edges.fromDurationMinutes, Float64Array),
    startFractions: packed(edges.startFractions, Float64Array),
    endFractions: packed(edges.endFractions, Float64Array),
    walkDistanceM: packed(edges.walkDistanceM, Float64Array),
    transitArrivalMinutes: packed(edges.transitArrivalMinutes, Float64Array),
  }
}

export function nativeSurface(result) {
  const surface = result.surface ?? {}
  const values = minutesArray(surface.values)
  return {
    schemaVersion: rasterSchema,
    sampling: surface.sampling,
    width: surface.width,
    height: surface.height,
    bounds: surface.bounds,
    values,
    fullValues: surface.fullValues == null ? values : minutesArray(surface.fullValues),
    fullBounds: surface.fullBounds ?? surface.bounds,
    nodes: [],
    edges: edgeBundle(surface.edges),
    diagnostics: result.diagnostics?.surface ?? {},
  }
}

function transitStatus(result, range) {
  const stops = Array.isArray(result.stops) ? result.stops.length : 0
  const clock = Number(range.departMinutes)
  const arriveBy = range.timePreference === 'arrive'
  const base = arriveBy ? {
    requestedArrivalMinutes: clock,
    windowStartMinutes: clock - Number(range.cutoffMinutes),
    reachedStops: stops,
  } : {
    requestedDepartureMinutes: clock,
    windowEndMinutes: clock + Number(range.cutoffMinutes),
    reachedStops: stops,
  }
  if ((range.mode ?? 'transit') !== 'transit') {
    return range.mode === 'drive'
      ? { ...base, status: 'drive_only', detail: 'Driving only; road-speed estimates.', reachedStops: 0 }
      : range.mode === 'bike' ? { ...base, status: 'bike_only', detail: 'Bicycle travel; includes pushing and endpoint walks.', reachedStops: 0 }
      : { ...base, status: 'walk_only', detail: 'Walking only.', reachedStops: 0 }
  }
  if (stops > 0) {
    return { ...base, status: 'reached', detail: arriveBy
      ? `${stops} transit stops reach the destination within the selected window.`
      : `${stops} transit stops are reachable within the selected window.` }
  }
  return {
    ...base,
    status: 'no_reachable_stops',
    detail: arriveBy
      ? 'Scheduled transit is present, but no transit stop reaches the destination within the selected window and access budget.'
      : 'Scheduled transit is present, but no transit stop is reachable within the selected window and access budget.',
  }
}

/** A native Reach Result as the range Studio's Reach composition expects. */
export function studioReachRange(result, range) {
  if (result.schema === 'vigo.distribution.v1') {
    const values = Float64Array.from(result.durationsSeconds[0], seconds => seconds === null ? Infinity : seconds / 60)
    return { schemaVersion: 'vigo.result.reach.v1', stops: [], scenarioStops: [], distribution: result,
      surface: { schemaVersion: rasterSchema, ...result.layout, values, fullValues: values,
        fullBounds: result.layout.bounds, nodes: [], edges: null, diagnostics: result.sampling },
      diagnostics: { owner: 'rust_standalone_runtime', algorithm: 'frequency-phase-v1',
        simulation: result.sampling, transit: { status: 'sampled', detail: `P${result.percentiles[0]} over ${result.sampling.sampleCount} departure/schedule samples` },
        search: { nativeQueryMs: result.timing.totalMs }, stopSelection: { candidates: 0, selected: 0, sampled: false } } }
  }

  const overlayStops = range.scenarioOverlay?.stops ?? []
  const overlayIds = new Set(overlayStops.map((stop, index) => String(stop?.id ?? `scenario:${index}`)))
  // Arrive-by runs planned services on the scenario's timetable view: a planned
  // stop on a GTFS stop is that stop, and a placed stop keeps its place and
  // label under an identifier of the view's own.
  const placed = stop => JSON.stringify([stop.coordinate, stop.label ?? stop.name])
  const placedStops = new Set(range.timePreference === 'arrive'
    ? overlayStops.filter(stop => !stop.stopId).map(placed)
    : [])
  const planned = stop => overlayIds.has(String(stop.stopId)) || placedStops.has(placed(stop))
  const allStops = (result.stops ?? []).map(stop => ({
    stopId: stop.stopId,
    name: stop.name,
    coordinate: stop.coordinate,
    durationMinutes: Number(stop.durationMinutes),
  }))
  const transit = result.diagnostics?.transit
  return {
    schemaVersion: 'vigo.result.reach.v1',
    stops: allStops.filter(stop => !planned(stop)),
    scenarioStops: allStops.filter(planned),
    surface: nativeSurface(result),
    diagnostics: {
      owner: 'rust_standalone_runtime',
      algorithm: range.mode === 'bike' ? result.diagnostics?.bike?.algorithm ?? 'bicycle_point_queries'
        : range.timePreference === 'arrive'
        ? 'rust_resident_reverse_connection_scan_many_to_one'
        : range.scenarioOverlay
        ? 'rust_resident_query_overlay_connection_scan_one_to_many'
        : 'rust_resident_connection_scan_one_to_many',
      transit: transitStatus(result, range),
      ...(range.mode === 'bike' ? { bike: result.diagnostics?.bike ?? {} } : {}),
      timetable: {
        ...(Number.isInteger(transit?.residentTrips) ? { residentTrips: transit.residentTrips } : {}),
        ...(transit && range.scenarioOverlay ? { scenarioOverlay: {
          overlayConnections: transit.overlayConnections ?? null,
          supplementalTransferEdges: transit.supplementalTransferEdges ?? null,
        } } : {}),
      },
      search: {
        engine: 'rust_standalone_runtime',
        reachedStops: allStops.length,
        excludedTrips: transit?.excludedTrips ?? 0,
        relaxedStops: transit?.relaxedStops ?? transit?.timetable?.relaxedStops ?? 0,
        ...(range.mode === 'bike' ? {} : { nativeQueryMs: Number(((transit?.queryNs ?? transit?.timetable?.queryNs ?? 0) / 1e6).toFixed(3)) }),
      },
      stopSelection: {
        candidates: allStops.length,
        selected: allStops.length,
        sampled: false,
        strategy: 'all-active-timetable-stops',
      },
      surface: result.diagnostics?.surface ?? {},
      totalMs: Number(Number(result.timing?.totalMs ?? 0).toFixed(3)),
    },
  }
}

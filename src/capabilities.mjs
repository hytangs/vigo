const capabilitySchemaVersion = 'vigo.capabilities.v3'
export const apiVersion = '1.0'
export const cityFormatVersion = 1
export const resultSchemaVersion = 1

export const supportedReachRasterSizes = Object.freeze([
  48,
  64,
  96,
  128,
  192,
  256,
  384,
  512,
  1024,
])

export const publicCliCommands = Object.freeze([
  'build',
  'build-scenarios',
  'capabilities',
  'inspect',
  'route',
  'matrix',
  'reach',
  'stream',
  'compare',
])

const supported = 'supported'
const unavailable = 'unavailable'
const modes = Object.freeze({ available: Object.freeze(['transit', 'walk', 'drive', 'bike']), unavailable: Object.freeze([]) })
/** Matrix modes that answer `includeJourneys`. */
export const matrixJourneyModes = Object.freeze(['transit', 'walk'])
const bike = Object.freeze({ profiles: Object.freeze(['fast', 'balanced', 'quiet']), speedKph: Object.freeze({ min: 5, max: 40 }), maxLts: Object.freeze({ min: 1, max: 4 }) })
const monteCarlo = Object.freeze({ schema: 'vigo.distribution.v1', method: 'frequency-phase-v1', modes: Object.freeze(['transit']), timePreferences: Object.freeze(['depart_at']), scheduledOnly: true, plannedServices: true, maximumDraws: 10000, maximumObservationBytes: 64 * 1024 * 1024 })

const queryFamilies = Object.freeze([
  Object.freeze({
    id: 'route',
    modes, bike, monteCarlo,
    flex: Object.freeze({ optIn: true, directOnly: false, transitTransfers: true, continuousStopping: true, wheelchair: true, conditionalBooking: true, confirmsAvailability: false }),
    suppliedTraffic: true,
    resident: true,
    transitStreetCacheControl: true,
    requireTransitRide: Object.freeze({ default: false }),
    horizonMinutes: Object.freeze({ min: 1, max: 2_880, default: 480 }),
    label: 'Route',
    maxTransfers: Object.freeze({ min: 0, max: 31, default: null }),
    alternatives: Object.freeze({ min: 0, max: 9, default: 0, detailedChoices: true, rankings: Object.freeze(['pareto', 'ranked']), timePreferences: Object.freeze(['depart_at']) }),
    purpose: 'Find and explain journeys between ordered points.',
    interfaces: Object.freeze({ studio: supported, python: supported, cli: supported }),
    options: Object.freeze([
      'transit, walk, drive, or bike',
      'depart at or arrive by',
      'departure window',
      'alternative journeys (Pareto or ranked)',
      'maximum transfers (0–31 or unlimited)',
      'live transit or supplied traffic when supported',
      'ordered waypoints',
      'batch requests',
    ]),
    objective: Object.freeze({
      default: 'earliest_arrival',
      available: Object.freeze(['earliest_arrival']),
      tieBreak: Object.freeze(['fewer_boardings', 'less_walking', 'stable_order']),
    }),
  }),
  Object.freeze({
    id: 'matrix',
    modes, bike, monteCarlo,
    flex: Object.freeze({ optIn: true, directOnly: false, transitTransfers: true, continuousStopping: true, wheelchair: true, conditionalBooking: true, maximumCells: 4096 }),
    suppliedTraffic: true,
    transitStreetCacheControl: true,
    requireTransitRide: Object.freeze({ default: false }),
    label: 'Matrix',
    journeys: true,
    journeyModes: matrixJourneyModes,
    maxTransfers: Object.freeze({ min: 0, max: 31, default: null }),
    resident: true,
    purpose: 'Compute travel times between sets of origins and destinations.',
    interfaces: Object.freeze({ studio: unavailable, python: supported, cli: supported }),
    options: Object.freeze([
      'one to many, many to one, or many to many',
      'transit, walk, drive, or bike',
      'scalar time and distance output',
      'optional compact transit journeys with walking, waiting, and transfers',
      'optional walking journeys along their street paths',
      'maximum transfers (0–31 or unlimited)',
    ]),
    time: Object.freeze({ available: Object.freeze(['depart_at', 'arrive_by']), unavailable: Object.freeze([]) }),
  }),
  Object.freeze({
    id: 'reach',
    bike, monteCarlo,
    resident: true,
    label: 'Reach',
    purpose: 'Map where the network can reach within one or more time limits.',
    interfaces: Object.freeze({ studio: supported, python: supported, cli: supported }),
    options: Object.freeze([
      'scheduled transit with walking access and egress',
      'from an origin, or toward a destination by a deadline',
      'area contours or reached streets',
      'street sampling or coordinate cell centers',
      'scenario comparison',
    ]),
    modes,
    time: Object.freeze({ available: Object.freeze(['depart_at', 'arrive_by']), unavailable: Object.freeze([]) }),
    note: 'Reach measures modeled network reach. It does not measure people, jobs, demand, or welfare.',
  }),
])

export const capabilityCatalog = Object.freeze({
  schemaVersion: capabilitySchemaVersion,
  wheelchair: Object.freeze({ supported: true, requiresCityProfile: 'wheelchair-strict-v1', unknownData: 'exclude', modes: ['transit', 'walk'], dataMode: 'scheduled' }),
  city: Object.freeze({ privateAccess: Object.freeze(['public', 'endpoints']), streetModes: Object.freeze(['walk', 'walk,drive', 'walk,bike', 'walk,drive,bike']) }),
  product: Object.freeze({
    name: 'VIGO',
    definition: 'VIGO turns GTFS and OSM into a city model for routing, network-wide travel-time analysis, and service-change testing.',
    model: Object.freeze(['City', 'Scenario', 'Query', 'Result']),
    queryFamilies: Object.freeze(['Route', 'Matrix', 'Reach']),
  }),
  interfaceStates: Object.freeze([supported, unavailable]),
  productLine: Object.freeze([
    Object.freeze({
      id: 'command',
      label: 'VIGO Engine',
      purpose: 'Build Cities and compute Route, Matrix, Reach, and Compare through the VIGO command and shared native runtime.',
    }),
    Object.freeze({
      id: 'studio',
      label: 'VIGO Studio',
      purpose: 'Build and explore a City, plan journeys, and compare network change.',
    }),
    Object.freeze({
      id: 'python',
      label: 'VIGO Python',
      purpose: 'Use the same City, Scenario, Route, Matrix, Reach, and Result model from Python.',
    }),
  ]),
  queries: queryFamilies,
  lenses: Object.freeze([
    Object.freeze({ id: 'services', label: 'Services', purpose: 'Inspect routes, stops, stations, patterns, and schedules.' }),
    Object.freeze({ id: 'playback', label: 'Playback', purpose: 'View scheduled or live vehicle state on the City.' }),
    Object.freeze({ id: 'source', label: 'Data', purpose: 'Inspect supplied GTFS and OSM coverage and warnings.' }),
    Object.freeze({ id: 'run-record', label: 'Run record', purpose: 'Explain the City revision, Scenario, Query, warnings, and timing behind a Result.' }),
  ]),
  scenario: Object.freeze({
    meaning: 'An immutable set of changes applied to one City revision.',
    canChange: Object.freeze(['planned transit service', 'live transit state', 'supplied traffic state']),
    cannotChange: Object.freeze(['query walking limits', 'the City source data', 'the City revision']),
    support: Object.freeze({
      plannedTransit: Object.freeze({
        route: Object.freeze({ supported: false, reason: 'planned_transit_route', available: Object.freeze(['reach']) }),
        matrix: Object.freeze({ supported: false, reason: 'planned_transit_matrix', available: Object.freeze(['reach']) }),
        reach: Object.freeze({ supported: true }),
      }),
      liveTransit: Object.freeze({
        route: Object.freeze({ supported: false, reason: 'live_transit_python', available: Object.freeze(['studio']) }),
        matrix: Object.freeze({ supported: false, reason: 'live_transit_matrix', available: Object.freeze([]) }),
        reach: Object.freeze({ supported: false, reason: 'live_transit_reach', available: Object.freeze([]) }),
      }),
      traffic: Object.freeze({
        route: Object.freeze({ supported: true, modes: Object.freeze(['drive']) }),
        matrix: Object.freeze({ supported: true, modes: Object.freeze(['drive']) }),
        reach: Object.freeze({ supported: false, reason: 'traffic_reach', available: Object.freeze(['drive_route', 'drive_matrix']) }),
      }),
    }),
  }),
})

export function vigoCapabilities(productVersion) {
  return {
    ...capabilityCatalog,
    productVersion,
    output: { requestServiceDate: true, streamFormats: ['public', 'detailed'], schemas: ['vigo.route.v1', 'vigo.matrix.v1', 'vigo.reach.v1', 'vigo.distribution.v1'], diagnostics: ['none', 'summary', 'profile', 'trace'], durationUnit: 'seconds', geometry: 'opt-in includeGeometry', trace: 'unstable internal ABI' },
    apiVersion,
    cityFormatVersion,
    resultSchemaVersion,
    reachRasterSizes: [...supportedReachRasterSizes],
    publicCliCommands: [...publicCliCommands],
  }
}

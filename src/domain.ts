export type Appearance = 'light' | 'dark'

export type Severity = 'info' | 'warning' | 'error'

export type Point = {
  x: number
  y: number
}

export type LngLat = [number, number]

export type FrequencyClass = 'high' | 'medium' | 'low'

export type GeometrySource = 'shape' | 'stop_sequence' | 'osm_drive'
export type ServiceDay = 'weekday' | 'saturday' | 'sunday'

export type ValidationIssue = {
  id: string
  severity: Severity
  table: string
  message: string
  rows: string[]
}

export type TableProfile = {
  name: string
  role: 'required' | 'optional'
  present: boolean
  rowCount: number
  fieldCount: number
  fields: string[]
  issueCount: number
}

export type TidesTableRole = 'event' | 'summary' | 'supporting'

export type TidesTableSummary = {
  name: string
  title: string
  role: TidesTableRole
  present: boolean
  rowCount: number
  fieldCount: number
  fields: string[]
  path?: string
}

export type TidesSummary = {
  schemaVersion: 'tides.v1'
  detected: boolean
  datapackage: boolean
  packageName?: string
  packageProfile?: string
  tableCount: number
  eventTableCount: number
  summaryTableCount: number
  supportingTableCount: number
  rowCount: number
  observedServiceDates: number
  performedTripCount: number
  stopVisitCount: number
  passengerEventCount: number
  vehicleLocationCount: number
  fareTransactionCount: number
  stationActivityCount: number
  vehicleCount: number
  deviceCount: number
  totalBoardings: number
  totalAlightings: number
  totalEntries: number
  totalExits: number
  totalFareTransactions: number
  totalFareRevenue: number
  maxDepartureLoad: number
  averageDwellSeconds?: number
  averageScheduleDeviationSeconds?: number
  scheduledTripRefs: number
  scheduledTripMatches: number
  scheduledTripUnmatched: number
  stopRefs: number
  stopMatches: number
  stopUnmatched: number
  linkScore: number
  tables: TidesTableSummary[]
  signals: string[]
}

export type StopMetric = {
  id: string
  name: string
  x: number
  y: number
  lat?: number
  lon?: number
  routes: string[]
  tripCount: number
  transferScore: number
  parentStationId?: string
  parentStationName?: string
  locationType?: number
  platformCode?: string
  wheelchairBoarding?: number
}

export type ScheduledTransferRule = {
  fromStopId: string
  toStopId: string
  transferType?: number
  minTransferTimeSeconds?: number
  fromRouteId?: string
  toRouteId?: string
  fromTripId?: string
  toTripId?: string
}

export type ScheduledPathway = {
  id: string
  fromStopId: string
  toStopId: string
  pathwayMode?: number
  isBidirectional?: boolean
  traversalTimeSeconds?: number
  lengthMeters?: number
  stairCount?: number
}

export type ScheduledStop = {
  stopId: string
  sequence: number
  progress: number
  shapeIndex?: number
  shapeDistanceKm?: number
}

export type ScheduledServiceCalendar = {
  startDate?: string
  endDate?: string
  weekdays?: number[]
  addedDates?: string[]
  removedDates?: string[]
  calendarDatesOnly?: boolean
}

export type ScheduledTrip = {
  tripId: string
  serviceId?: string
  serviceDays?: ServiceDay[]
  serviceCalendar?: ScheduledServiceCalendar
  routeId: string
  patternId?: string
  directionId?: string
  firstDepartureMinutes: number
  lastArrivalMinutes: number
  frequencyWindows?: { startSeconds: number; headwaySeconds: number; departures: number }[]
  /** Where the trip calls. Trips that call at the same stops share one list. */
  stops: ScheduledStop[]
  /** Arrival and departure in service minutes at each stop, in turn. */
  times: Array<number | null>
}

export type RouteMetric = {
  id: string
  routeId?: string
  routeType?: number
  patternId?: string
  directionId?: string
  shapeId?: string
  shortName: string
  longName: string
  color: string
  tripCount: number
  stopCount: number
  headwayMinutes: number
  spanHours: number
  serviceHours: number
  serviceShare?: number
  frequencyClass?: FrequencyClass
  patternRank?: number
  serviceVariantCount?: number
  /** `empty`: the timetable was read and holds no stops for this route. */
  analysisSource?: 'atlas' | 'focused' | 'empty'
  analysisServiceDate?: string
  geometrySource?: GeometrySource
  distanceKm?: number
  scheduledSpeedKph?: number
  firstDepartureMinutes?: number
  lastArrivalMinutes?: number
  stopPairCount?: number
  segmentCount?: number
  status: 'baseline' | 'added' | 'changed' | 'removed' | 'unchanged'
  coordinates?: LngLat[]
  points: Point[]
  stopIds: string[]
  scheduledTrips?: ScheduledTrip[]
}

/** The part of an analysed stop pair that Studio keeps; the API sends more. */
export type StopPairMetric = {
  id: string
  patternId: string
  fromStopId: string
  toStopId: string
  sequence: number
  medianRuntimeMinutes: number
}

export type MapPreviewCoverage = {
  rawRouteRows: number
  publicRouteIdentities: number
  tripsIndexed: number
  stopTimesScanned: number
  stopsIndexed: number
  stopPairsIndexed: number
  capped: boolean
  timetableDeferred: boolean
  previewStrategy?: string
  tripCountStrategy?: string
  sourceScope?: string
  routeLimit?: number
  connectionsPerRouteLimit?: number
  routeGeometryIndexed?: number
  routeGeometryComplete?: boolean
  shapeGeometryIndexed?: number
  transportLod?: {
    publicRoutes: number
    stops: number
    shapePoints: number
    stopPairsDeferred: number
  }
}

export type MapPreview = {
  routes: RouteMetric[]
  stops: StopMetric[]
  stopPairs?: StopPairMetric[]
  transferRules?: ScheduledTransferRule[]
  pathways?: ScheduledPathway[]
  coverage?: MapPreviewCoverage
}

export type RealtimeVehicle = {
  sourceUrl?: string
  sourceScope?: string
  sourceFeedTimestamp?: number
  directionId?: number
  entityId?: string
  currentStopSequence?: number
  id: string
  label?: string
  licensePlate?: string
  routeId?: string
  tripId?: string
  startDate?: string
  startTime?: string
  stopId?: string
  currentStatus?: string
  congestionLevel?: string
  carriages?: RealtimeCarriage[]
  occupancyStatus?: string
  occupancyPercentage?: number
  timestamp?: number
  lat?: number
  lon?: number
  bearing?: number
  speed?: number
}

export type RealtimeTripUpdate = {
  sourceUrl?: string
  sourceScope?: string
  sourceFeedTimestamp?: number
  directionId?: number
  vehicleId?: string
  vehicleLabel?: string
  tripDelaySeconds?: number
  id: string
  routeId?: string
  tripId?: string
  startDate?: string
  startTime?: string
  scheduleRelationship?: string
  timestamp?: number
  delaySeconds?: number
  stopUpdateCount: number
  nextStopId?: string
  nextStopSequence?: number
  stopTimeUpdates?: Array<{
    stopSequence?: number
    stopId?: string
    scheduleRelationship?: string
    arrival?: {
      delay?: number
      time?: number
      uncertainty?: number
      scheduledTime?: number
    }
    departure?: {
      delay?: number
      time?: number
      uncertainty?: number
      scheduledTime?: number
    }
  }>
}

export type RealtimeAlert = {
  sourceUrl?: string
  sourceScope?: string
  sourceFeedTimestamp?: number
  id: string
  cause?: string
  effect?: string
  severity?: string
  header?: string
  description?: string
  url?: string
  routeIds: string[]
  stopIds: string[]
  activePeriods: Array<{ start?: number; end?: number }>
}

export type RealtimeSnapshot = {
  routingSnapshotId?: string
  feeds?: Array<{ sourceUrl: string; kind: string; sourceScope?: string; fetchedAt: string; feedTimestamp?: number; feedVersion?: string; incrementality?: string; freshness?: RealtimeSnapshot['freshness']; error?: string }>
  sourceUrl?: string
  sourceUrls?: string[]
  fetchedAt: string
  feedTimestamp?: number
  freshness?: {
    status: 'fresh' | 'stale' | 'unknown'
    ageSeconds?: number
    thresholdSeconds: number
  }
  feedVersion?: string
  gtfsRealtimeVersion?: string
  incrementality?: string
  contentType?: string
  entityCount: number
  counts: {
    vehicles: number
    tripUpdates: number
    alerts: number
    other: number
  }
  vehicles: RealtimeVehicle[]
  tripUpdates: RealtimeTripUpdate[]
  alerts: RealtimeAlert[]
}

export type FeedSummary = {
  handoff?: { app: 'VTFS'; project: string; scenario?: string; sourceCity?: string; sourceScenario?: string }
  id: string
  name: string
  provider: string
  versionLabel: string
  importedAt: string
  source: 'local-file' | 'url' | 'bundle'
  fileName: string
  fileSize: number
  qualityScore: number
  routeCount: number
  stopCount: number
  tripCount: number
  transferCandidates: number
  requiredTables: Record<string, boolean>
  optionalTables: Record<string, boolean>
  tableProfiles?: TableProfile[]
  warnings: ValidationIssue[]
  routeMetrics: RouteMetric[]
  stopMetrics: StopMetric[]
  mapPreview?: MapPreview
  routingStore?: {
    schemaVersion: 'vigo.routing.store.v4'
    status: 'building' | 'ready' | 'failed'
    sourceFingerprint?: string
    sourceStores?: Array<{ scope: string; sourceFingerprint?: string }>
    routingEligibility?: 'exact' | 'qualified' | 'unsupported'
    fileName: string
    bytes: number
    connectionCount: number
    builtAt: string
    blockingRoutingFeatures?: Array<{ code: string; count: number; detail: string }>
    routingLimitations?: Array<{ code: string; count?: number; exactness?: string; detail: string }>
  }
  tides?: TidesSummary
}

export type RoutingStoreMetadata = NonNullable<FeedSummary['routingStore']>

export type JobRecord = {
  id: string
  kind: string
  label: string
  status: 'queued' | 'running' | 'complete' | 'failed' | 'cancelled'
  progress: number
  createdAt: string
  updatedAt?: string
  phaseStartedAt?: string
  work?: { completed: number; total?: number; unit: string }
  phase?: string
  detail?: string
  error?: string
  failureCode?: string
  retryable?: boolean
  privateAccess?: 'public' | 'endpoints'
  retryOf?: string
  sourceFile?: string
  preparation?: {
    schemaVersion: 'vigo.preparation.v1'
    totalMs: number
    phaseTimingsMs: Record<string, number>
    completedAt: string
    compiler?: {
      processes: number
      peakRssBytes: number
      lastProcess: {
        pid: number
        exited: boolean
        peakRssBytes: number
        memory: { rss: number; heapTotal: number; heapUsed: number; external: number; arrayBuffers: number }
      }
    }
  }
  phaseTimingsMs?: Record<string, number>
  finishedAt?: string
  output?: string
  result?: { feedId?: string; [key: string]: unknown }
}

export type ArtifactRecord = {
  id: string
  schemaVersion: string
  type: string
  title: string
  createdAt: string
  sourceFeedIds: string[]
}

export type VigoProject = {
  publicRouting?: { coverage: string; coverageUrl?: string; realtime: boolean; bounds: [number, number, number, number] }
  /** Default routing source when this City contains alternative networks. */
  defaultRoutingFeedId?: string
  schemaVersion: string
  id: string
  name: string
  region: string
  createdAt: string
  updatedAt: string
  storagePath: string
  summary: {
    feeds: number
    routes: number
    stops: number
    transferCandidates: number
    qualityScore: number
  }
  feeds: FeedSummary[]
  jobs: JobRecord[]
  artifacts: ArtifactRecord[]
  routingStore?: RoutingStoreMetadata | null
  /** The transit network's vector tiles per scope (the bundle and each feed id): revision and framed extent. */
  networkTiles?: Record<string, { revision: string; bounds: [LngLat, LngLat] | null }>
  osmStreetIndex?: {
    schemaVersion: 'vigo.street.store.v6'
    status: 'building' | 'ready' | 'failed'
    fileName: string
    sourceBytes: number
    bytes: number
    storageLayout?: string
    terminalAccess?: { model: 'public' | 'authorized_endpoints'; authorizedGateNodes?: number }
    runtimeCompaction?: {
      storageLayout?: string
      beforeBytes?: number
      afterBytes?: number
      bytesSaved?: number
    }
    nodeCount: number
    walkNodeCount?: number
    edgeCount: number
    wayCount: number
    driveNodeCount?: number
    driveEdgeCount?: number
    driveWayCount?: number
    drivingWeightModel?: string
    driveSnapshot?: Record<string, unknown>
    cch?: {
      ready?: boolean
      format?: string
      nodeCount?: number
      edgeCount?: number
      cchArcCount?: number
      distanceUnitsPerMeter?: number
      structureFile?: string
      metricFile?: string
    }
    directionRestrictedWayCount?: number
    directionExcludedWayCount?: number
    uncertainConveyingWayCount?: number
    builtAt: string
  } | null
}

export type LayerKey = 'routes' | 'stops' | 'transfers' | 'coverage' | 'scenario' | 'access'

export type LayerState = Record<LayerKey, boolean> & { vehicles?: boolean }

export type GtfsRouteStatusFilter = 'all' | 'baseline' | 'added' | 'changed' | 'removed' | 'unchanged'

export type Basemap = 'none' | 'offline' | 'minimal' | 'streets' | 'dark' | 'terrain'

export type NetworkLens = 'network' | 'shape' | 'service' | 'transfer' | 'risk'

export const basemapLabels: Record<Basemap, string> = {
  none: 'No background',
  offline: 'Local map',
  minimal: 'Light map',
  streets: 'Street map',
  dark: 'Dark map',
  terrain: 'Detailed map',
}

export const basemapDescriptions: Record<Basemap, string> = {
  none: 'Show only your network and routes.',
  offline: 'Roads and water from this City. Works offline.',
  minimal: 'A light backdrop from OpenFreeMap. Requires internet.',
  streets: 'Street detail from OpenStreetMap. Requires internet.',
  dark: 'A dark backdrop from OpenFreeMap. Requires internet.',
  terrain: 'More place detail from OpenFreeMap. Requires internet.',
}

export const initialLayers: LayerState = {
  routes: true,
  stops: true,
  transfers: true,
  coverage: false,
  scenario: true,
  access: false,
}

const numberFormatter = new Intl.NumberFormat('en-US')

export function formatNumber(value: number) {
  return numberFormatter.format(Math.round(value))
}

export function classNames(...values: Array<string | false | null | undefined>) {
  return values.filter(Boolean).join(' ')
}

export type RealtimeCarriage = {
  id?: string
  label?: string
  carriageSequence: number
  occupancyStatus?: string
  occupancyPercentage?: number
}

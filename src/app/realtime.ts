import type { RealtimeSnapshot } from '../domain'
import { realtimeSources, type RealtimeSource } from '../shared/realtime-sources.mjs'
export { realtimeSources, maximumRealtimeSources, type RealtimeSource } from '../shared/realtime-sources.mjs'

export type RealtimeInspectRequest = { sources: RealtimeSource[] }

export const realtimeRefreshMs = 60_000
export const mbtaRealtimeSources: RealtimeSource[] = [
  { kind: 'vehicles', url: 'https://cdn.mbta.com/realtime/VehiclePositions.pb' },
  // MBTA names trips that carry no passengers NONREV-.
  { kind: 'tripUpdates', url: 'https://cdn.mbta.com/realtime/TripUpdates.pb', nonRevenueTripIdPrefixes: ['NONREV-'] },
  { kind: 'alerts', url: 'https://cdn.mbta.com/realtime/Alerts.pb' },
]

export function realtimeRequestFromSources(sources: RealtimeSource[]): RealtimeInspectRequest {
  return { sources: realtimeSources({ sources }) }
}

// Positions are for the map. Route needs the observations, alerts and feed
// metadata, including per-source timestamps, but never the vehicle layer.
export function routingSnapshot(snapshot: RealtimeSnapshot | null) {
  if (!snapshot) return undefined
  const { vehicles: _vehicles, routingSnapshotId: _id, ...routing } = snapshot
  return routing
}

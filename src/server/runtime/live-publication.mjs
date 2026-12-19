import { randomUUID } from 'node:crypto'
import { inheritedTrips, maxTripCorrections, tripEdits, unreadTrips } from '../realtime-snapshot.mjs'

// Immutable wire rows let an old, busy worker install the full observation
// without making every resident worker receive it again. Keep no chain of
// previous publications, even when a city stays connected for days.
const contents = new WeakMap()
const canonicalWire = entry => entry.wire ??= JSON.stringify(entry.row)
const encodeRow = (row, clock, entry) => {
  // Callers may replace or reorder observations. Only an exact immutable
  // observation can inherit the corresponding cached wire row.
  const canonical = entry?.observation === row ? entry?.row : undefined
  if (canonical && row.sourceFeedTimestamp === clock) {
    return canonicalWire(entry)
  }
  // A single-source feed repeats its header clock on every trip. Inherit
  // the header where equivalent, preserving distinct clocks in merged feeds.
  if (clock != null && row?.sourceFeedTimestamp === clock) {
    const { sourceFeedTimestamp, ...rest } = row
    return JSON.stringify(rest)
  }
  return JSON.stringify(row) ?? 'null'
}

function publish(header, rows, rowBytes, previous, changes) {
  const id = randomUUID()
  const prefix = JSON.stringify({ kind: 'realtimeInstall', id, warm: false, snapshot: { ...header, tripUpdates: [] } }).slice(0, -3)
  const suffix = ']}}\n'
  const bytes = Buffer.byteLength(prefix) + rowBytes + Math.max(0, rows.length - 1) + suffix.length
  let line
  const base = contents.get(previous)
  let delta
  if (base && changes && changes.length <= maxTripCorrections) {
    const clock = header.feedTimestamp
    const changedClock = clock !== base.header.feedTimestamp
    if (!changedClock || Number.isSafeInteger(clock)) {
      const start = JSON.stringify({ kind: 'realtimeInstall', id, warm: false,
        delta: { baseId: previous.id, feedTimestamp: changedClock ? clock : undefined } }).slice(0, -2)
      const pairs = changes.map(i => `[${i},${rows[i]}]`).join(',')
      delta = Object.freeze({ baseId: previous.id, line: generation =>
        `${start},"rows":[${pairs}],"baseGeneration":${generation}}}\n` })
    }
  }
  const publication = Object.freeze({ id, bytes, delta, get line() { return line ??= prefix + rows.join(',') + suffix } })
  contents.set(publication, { header, rows, rowBytes })
  return publication
}

// A producer with indexed corrections can publish directly without comparing,
// parsing or serializing the other trips. A missed base still has a full line.
export function correctPublication(previous, corrections, feedTimestamp) {
  const base = contents.get(previous)
  if (!base) throw new TypeError('A resident publication is required')
  const header = { ...base.header, feedTimestamp: feedTimestamp ?? base.header.feedTimestamp }
  const rows = base.rows.slice()
  let rowBytes = base.rowBytes
  const changes = []
  for (const [i, record] of corrections) {
    if (!Number.isSafeInteger(i) || i < 0 || i >= rows.length || i <= (changes.at(-1) ?? -1)) {
      throw new RangeError('Expected increasing trip update indices')
    }
    const row = encodeRow(record, header.feedTimestamp)
    rowBytes += Buffer.byteLength(row) - Buffer.byteLength(rows[i])
    rows[i] = row
    changes.push(i)
  }
  return publish(header, rows, rowBytes, previous, changes)
}

// The agency adapter receives FULL_DATASET observations. Compare their rows
// at poll time, once per observation, outside routing and worker dispatch.
export function routingPublication(snapshot, previous) {
  const unread = unreadTrips(snapshot)
  const edits = tripEdits(unread)
  const publication = fromSnapshot(snapshot, previous, unread, edits)
  if (edits) contents.get(publication).source = edits.id
  return publication
}

function fromSnapshot(snapshot, previous, unread, edits) {
  const { feedTimestamp, alerts, incrementality, timezone, failedFeeds } = snapshot
  const rowsIn = unread ?? snapshot.tripUpdates
  const entries = unread ? undefined : inheritedTrips(rowsIn)
  const wire = i => unread
    ? canonicalWire(unread[i])
    : encodeRow(rowsIn[i], feedTimestamp, entries?.[i])
  const header = JSON.parse(JSON.stringify({ feedTimestamp, alerts, incrementality, timezone, failedFeeds }))
  const base = contents.get(previous)
  const context = ({ feedTimestamp: _clock, ...fields }) => JSON.stringify(fields)
  const compare = base && base.rows.length === rowsIn.length && context(header) === context(base.header)
  if (compare) {
    const corrections = []
    // A skipped poll, new source policy or caller-visible trip array
    // requires the full comparison. The base must match this projection.
    const changed = edits?.base === base.source ? edits?.changes : undefined
    const count = changed ? changed.length : rowsIn.length
    for (let j = 0; j < count; j++) {
      const i = changed ? changed[j] : j
      if (wire(i) !== base.rows[i]) {
        corrections.push([i, unread ? unread[i].row : rowsIn[i]])
        if (corrections.length > maxTripCorrections) break
      }
    }
    if (corrections.length <= maxTripCorrections && (feedTimestamp === base.header.feedTimestamp || Number.isSafeInteger(feedTimestamp))) {
      return correctPublication(previous, corrections, feedTimestamp)
    }
  }
  const rows = rowsIn.map((_, i) => wire(i))
  return publish(header, rows, rows.reduce((n, row) => n + Buffer.byteLength(row), 0))
}

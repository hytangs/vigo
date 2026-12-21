import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'

// Fixture T1 reaches X at 08:10. T2 leaves X at 08:15. Compare a resident
// stream against the two actual clocks, including a miss by one second.
export function checkRealtimeTransfers(binary, city, base, env) {
  const feedTimestamp = Math.floor(Date.now() / 1000)
  const requests = []
  const expected = []
  for (const first of [-60, 0, 240, 299, 300, 301, 360, 600]) {
    for (const second of [0, 1, 60, 300]) {
      const tripUpdates = [
        { tripId: 'T1', stopTimeUpdates: [{ stopId: 'A', departure: { delay: first } }, { stopId: 'X', arrival: { delay: first } }] },
        { tripId: 'T2', delaySeconds: second },
      ]
      for (const minimumTransferBufferMinutes of [0, 1, 5]) {
        for (const arrive of [false, true]) {
          requests.push({ kind: 'route', ...base, minimumTransferBufferMinutes, horizonMinutes: 90,
            ...(arrive ? { time: '08:40', timePreference: 'arrive_by' } : {}),
            realtimeSnapshot: { feedTimestamp, tripUpdates } })
          expected.push({ ready: first + minimumTransferBufferMinutes * 60 <= 300 + second, first, second })
        }
      }
    }
  }
  const stream = spawnSync(binary, ['stream', '--city', city], {
    input: requests.map(q => JSON.stringify(q)).join('\n') + '\n', env, encoding: 'utf8', maxBuffer: 32 * 1024 * 1024,
  })
  assert.equal(stream.status, 0, stream.stderr)
  const results = stream.stdout.trim().split('\n').map(line => JSON.parse(line))
  assert.equal(results.length, requests.length)
  const clock = seconds => [Math.floor(seconds / 3600), Math.floor(seconds / 60) % 60, seconds % 60]
    .map(n => String(n).padStart(2, '0')).join(':')
  results.forEach((result, i) => {
    const { ready, first, second } = expected[i]
    const label = JSON.stringify(requests[i])
    assert.equal(result.status, ready ? 'ok' : 'not_found', label)
    assert.equal(result.meta.realtime.status, 'applied', label)
    if (!ready) return
    const rides = result.journey.legs.filter(leg => leg.type === 'transit')
    assert.deepEqual(rides.map(leg => leg.trip.id), ['T1', 'T2'], label)
    assert.equal(rides[0].arrivalTime, clock(490 * 60 + first), label)
    assert.equal(rides[1].departureTime, clock(495 * 60 + second), label)
    assert.equal(result.journey.arrivalTime, clock(510 * 60 + second), label)
  })
  return requests.length
}

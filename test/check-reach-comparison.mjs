import assert from 'node:assert/strict'
import { nativeReachComparison, nativeReachCounts, nativeReachEncoding } from '../src/server/native-routing-kernel.mjs'

const reachChangeCounts = (...args) => nativeReachComparison(...args).counts
const reachChangeStats = (...args) => nativeReachComparison(...args).stats

const before = new Float64Array([10, 20, 30, Infinity, 25.01, Infinity])
const after = new Float64Array([9, 40, Infinity, 20, 25, Infinity])
assert.deepEqual(reachChangeCounts(before, after, [15, 30, 45]), [
  { cutoffMinutes: 15, improvedPixels: 1, worsenedPixels: 0 },
  { cutoffMinutes: 30, improvedPixels: 2, worsenedPixels: 2 },
  { cutoffMinutes: 45, improvedPixels: 2, worsenedPixels: 2 },
])
assert.deepEqual(reachChangeCounts(before, before, [15, 30]).map(row => [row.improvedPixels, row.worsenedPixels]), [[0, 0], [0, 0]])
assert.throws(() => reachChangeCounts([10], [], [15]), /equal lengths/)
assert.deepEqual(reachChangeCounts([Infinity], [Infinity], [15]), [{ cutoffMinutes: 15, improvedPixels: 0, worsenedPixels: 0 }])
// Raw values retain an improvement that rounds to one identical display value.
assert.equal(reachChangeCounts([10.04], [9.98], [15])[0].improvedPixels, 1)
// Newly reached, lost and shared cells; mean minutes saved over shared cells only.
assert.deepEqual(reachChangeStats(before, after, [15, 30]), [
  { cutoffMinutes: 15, newPixels: 0, lostPixels: 0, commonPixels: 1, meanSavedMinutes: 1 },
  { cutoffMinutes: 30, newPixels: 1, lostPixels: 2, commonPixels: 2, meanSavedMinutes: 0.505 },
])
assert.deepEqual(reachChangeStats([Infinity], [Infinity], [15]), [{ cutoffMinutes: 15, newPixels: 0, lostPixels: 0, commonPixels: 0, meanSavedMinutes: 0 }])
assert.deepEqual(nativeReachCounts(before, [15, 30, 45]), [1, 4, 4])
const encoded = Buffer.from(nativeReachEncoding([-1, 0, 0.05, 3.75, 6553.5, Infinity, NaN]), 'base64')
assert.deepEqual(Array.from({ length: 7 }, (_, i) => encoded.readUInt16LE(i * 2)), [0, 0, 1, 38, 65534, 65535, 65535])
console.log('Reach comparisons retain cutoff-specific gains/losses, no-data cells, the existing tolerance, and raw precision before display quantization.')

import assert from 'node:assert/strict'
import fs from 'node:fs/promises'
import os from 'node:os'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { PbfWriter } from 'pbf'
import { buildNationalOsmStore } from '../src/server/national-osm-store.mjs'

const encode = (write, value) => { const p = new PbfWriter(); write(value, p); return Buffer.from(p.finish()) }
const delta = values => values.map((v, i) => v - (values[i - 1] ?? 0))
function network(dense, nodes, ways, corrupt) {
  const strings = ['']
  const index = new Map()
  const intern = s => {
    if (!index.has(s)) index.set(s, strings.push(s) - 1)
    return index.get(s)
  }
  const writeTags = (p, tags) => {
    p.writePackedVarint(2, Object.keys(tags).map(intern))
    p.writePackedVarint(3, Object.values(tags).map(intern))
  }
  const points = encode((_, p) => {
    if (dense) p.writeMessage(2, (_, p) => {
      p.writePackedSVarint(1, delta(nodes.map(node => node.id)))
      p.writePackedSVarint(8, delta(nodes.map(node => node.lat)))
      p.writePackedSVarint(9, delta(nodes.map(node => node.lon)))
      const values = nodes.flatMap(({ tags }) => [...Object.entries(tags).flat().map(intern), 0])
      if (corrupt === 'delimiter') values.pop()
      if (corrupt === 'string') values[1] = 999
      p.writePackedVarint(10, values)
    }, null)
    else nodes.forEach(({ id, lat, lon, tags }, i) => p.writeMessage(1, (_, p) => {
      p.writeSVarintField(1, id)
      if (i !== 1 || corrupt !== 'lat') p.writeSVarintField(8, lat)
      if (i !== 1 || corrupt !== 'lon') p.writeSVarintField(9, lon)
      writeTags(p, tags)
    }, null))
  }, null)
  const roads = encode((_, p) => {
    ways.forEach(({ tags, refs }, i) => p.writeMessage(3, (_, p) => {
      p.writeVarintField(1, 10 + i)
      writeTags(p, tags)
      p.writePackedSVarint(8, delta(refs))
    }, null))
  }, null)
  const raw = encode((_, p) => {
    p.writeMessage(1, (_, p) => { for (const s of strings) p.writeStringField(1, s) }, null)
    p.writeBytesField(2, points)
    p.writeBytesField(2, roads)
  }, null)
  const frame = (type, raw) => {
    const blob = encode((raw, p) => { p.writeBytesField(1, raw); p.writeVarintField(2, raw.length) }, raw)
    const header = encode((_, p) => { p.writeStringField(1, type); p.writeVarintField(3, blob.length) }, null)
    const size = Buffer.alloc(4); size.writeUInt32BE(header.length)
    return Buffer.concat([size, header, blob])
  }
  const header = encode((_, p) => { p.writeStringField(4, 'OsmSchema-V0.6'); if (dense) p.writeStringField(4, 'DenseNodes') }, null)
  return Buffer.concat([frame('OSMHeader', header), frame('OSMData', raw)])
}
function fixture(dense, nodeTags, corrupt, wheelchair = false) {
  const ids = [5100000001, 5100000002, 5100000003, 5100000004]
  if (corrupt === 'zero-id') ids[1] = 0
  const refs = corrupt === 'gap' ? [ids[0], 5100000999, ...ids.slice(2)] : ids
  const nodes = ids.map((id, i) => ({ id, lat: 0, lon: i * 10000, tags: i === 1 ? nodeTags : {} }))
  const tags = { highway: 'residential', ...(wheelchair && { wheelchair: 'yes' }) }
  return network(dense, nodes, [{ tags, refs }], corrupt)
}

// Name, node tags, blocked for walking, blocked for driving.
const nodeCases = [
  ['private-gate', { barrier: 'gate', access: 'private' }, true, true],
  ['foot-override', { barrier: 'gate', access: 'private', foot: 'yes' }, false, true],
  ['wall', { barrier: 'wall' }, true, true], ['inherited-gate', { barrier: 'gate' }, false],
  ['locked-gate', { barrier: 'gate', foot: 'yes', locked: 'yes' }, true, true],
  ['conditionally-locked-gate', { barrier: 'gate', 'locked:conditional': 'yes @ (sunset-sunrise)' }, true, true],
  ['foot-denied-gate', { barrier: 'gate', foot: 'no', access: 'yes' }, true],
  ['unknown-turnstile', { barrier: 'full-height_turnstile' }, true, true],
  ['timed-gate', { barrier: 'gate', opening_hours: 'Mo-Fr 08:00-17:00' }, true, true],
  ['all-day-gate', { barrier: 'gate', opening_hours: '24/7' }, false],
  ['motorcar-denied', { motorcar: 'no', foot: 'yes' }, false, true],
  ['motorcar-override', { access: 'private', motorcar: 'yes' }, true],
  ['bollard', { barrier: 'bollard' }, false, true],
  ['movable-bollard', { barrier: 'bollard', motor_vehicle: 'yes' }, false],
  ['vehicle-conditional', { barrier: 'gate', 'motor_vehicle:conditional': 'no @ (Su)' }, false, true],
  ['public-gate', { barrier: 'gate', access: 'yes' }, false],
  ['conditional', { foot: 'yes', 'foot:conditional': 'no @ (Mo-Fr)' }, true],
  ['redundant-open-conditional', { foot: 'permissive', 'foot:conditional': 'yes @ (Mo-Su 08:00-17:00)' }, false],
  ['general-conditional-foot-override', { foot: 'yes', 'access:conditional': 'no @ (01:00-06:00)' }, false, true],
  ['conditional-only-permission', { foot: 'no', 'foot:conditional': 'yes @ (Mo-Su 08:00-17:00)' }, true],
]

// Each independent pair has its own way. The expected masks come directly
// from the input tables. Compare exact directed edges, including duplicates.
async function checkDirections(folder, dense) {
  const forward = 1, reverse = 2, both = forward | reverse
  const directions = [
    [{}, both], [{ oneway: 'yes' }, forward], [{ oneway: '-1' }, reverse], [{ oneway: 'reversible' }, 0],
    [{ oneway: 'yes', 'oneway:motorcar': 'no' }, both],
    [{ oneway: 'yes', 'oneway:motor_vehicle': '-1' }, reverse],
    [{ 'oneway:conditional': 'yes @ (Mo-Fr 07:00-19:00; Sa 09:00-17:00)' }, forward],
    [{ 'oneway:motorcar:conditional': '-1 @ (Sa-Su)' }, reverse],
    [{ 'oneway:conditional': 'yes @ (Sa); -1 @ (Su)' }, 0],
    [{ 'oneway:motorcar': 'no', 'oneway:conditional': 'yes @ (Mo-Fr)' }, both],
  ]
  const pedestrian = [
    [{}, both], [{ 'oneway:foot': 'yes' }, forward], [{ 'oneway:foot': '-1' }, reverse], [{ foot: 'no' }, 0],
    [{ 'foot:forward:conditional': 'no @ (Su)' }, reverse], [{ 'foot:backward:conditional': 'no @ (Su)' }, forward],
    [{ 'foot:forward': 'no', 'foot:backward': 'no' }, 0], [{ foot: 'yes', 'foot:conditional': 'yes @ (Su)' }, both],
  ]
  const motor = [
    [{}, both], [{ 'vehicle:backward': 'no' }, forward], [{ 'motorcar:forward': 'private' }, reverse],
    [{ 'motor_vehicle:backward:conditional': 'no @ (Mo-Fr)' }, forward], [{ motorcar: 'private' }, 0],
    [{ 'motorcar:forward:conditional': 'no @ (Su)' }, reverse], [{ vehicle: 'no', motorcar: 'yes' }, both],
    [{ motor_vehicle: 'no' }, 0],
  ]
  const nodes = [], ways = []
  for (const [name, node, blocked, driveBlocked] of nodeCases) for (const [oneway, car] of directions) {
    for (const [foot, walk] of pedestrian) for (const [access, allowed] of motor) {
      const id = 6100000000 + nodes.length
      const refs = [id, id + 1]
      const tagged = ways.length % 2
      refs.forEach((id, side) => nodes.push({
        id, lat: 389000000 + Math.floor(nodes.length / 200) * 2000, lon: -770500000 + (nodes.length % 200) * 2000,
        tags: side === tagged ? node : {},
      }))
      ways.push({ name, refs, tags: { highway: 'residential', ...oneway, ...foot, ...access },
        edges: blocked ? 0 : walk, drive_edges: driveBlocked ? 0 : car & allowed })
    }
  }
  const pbfPath = path.join(folder, `directions-${dense}.pbf`), outputPath = `${pbfPath}.sqlite`
  await fs.writeFile(pbfPath, network(dense, nodes, ways))
  await buildNationalOsmStore({ pbfPath, outputPath })
  const db = new DatabaseSync(outputPath, { readOnly: true })
  try {
    for (const table of ['edges', 'drive_edges']) {
      const expected = new Set()
      ways.forEach(({ refs: [a, b], [table]: mask }, i) => {
        if (mask & forward) expected.add(`${10 + i}/${a}/${b}`)
        if (mask & reverse) expected.add(`${10 + i}/${b}/${a}`)
      })
      for (const { from_node: a, to_node: b, way_id: id } of db.prepare(`SELECT from_node, to_node, way_id FROM ${table}`).all()) {
        if (!expected.delete(`${id}/${a}/${b}`)) assert.fail(`Unexpected ${table} edge ${a} → ${b} for ${JSON.stringify(ways[id - 10])}`)
      }
      if (expected.size) {
        const missing = expected.values().next().value
        assert.fail(`Missing ${table} edge ${missing} for ${JSON.stringify(ways[Number(missing.split('/')[0]) - 10])}`)
      }
    }
  } finally { db.close() }
  return ways.length * 4
}

const folder = await fs.mkdtemp(path.join(os.tmpdir(), 'vigo-node-access-'))
try {
  const checked = await checkDirections(folder, false) + await checkDirections(folder, true)
  console.log(`OSM node and way access passed ${checked} directional checks.`)
  for (const dense of [false, true]) for (const [name, tags, blocked, driveBlocked = false] of nodeCases) {
    const pbfPath = path.join(folder, `${dense}-${name}.pbf`), outputPath = `${pbfPath}.sqlite`
    await fs.writeFile(pbfPath, fixture(dense, tags))
    await buildNationalOsmStore({ pbfPath, outputPath })
    const db = new DatabaseSync(outputPath, { readOnly: true })
    assert.deepEqual(db.prepare('SELECT DISTINCT from_node AS id FROM drive_edges ORDER BY id').all().map(row => row.id),
      driveBlocked ? [5100000003, 5100000004] : [5100000001, 5100000002, 5100000003, 5100000004], name)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM edges').get().n, blocked ? 2 : 6)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM walk_nodes').get().n, blocked ? 2 : 4)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM edges WHERE from_node=5100000002 OR to_node=5100000002').get().n, blocked ? 0 : 4)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM drive_edges').get().n, driveBlocked ? 2 : 6, name)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM drive_edges WHERE from_node=5100000002 OR to_node=5100000002').get().n, driveBlocked ? 0 : 4, name)
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM edges LEFT JOIN walk_nodes ON from_node=node_id WHERE node_id IS NULL').get().n, 0,
      'A segment after a rejected node must still insert its first walk vertex.')
    assert.equal(JSON.parse(db.prepare("SELECT value FROM metadata WHERE key='blockedWalkNodeCount'").get().value), blocked ? 1 : 0)
    db.close()
  }
  for (const dense of [false, true]) for (const corrupt of ['gap', 'zero-id']) {
    const pbfPath = path.join(folder, `${dense}-${corrupt}.pbf`), outputPath = `${pbfPath}.sqlite`
    await fs.writeFile(pbfPath, fixture(dense, {}, corrupt))
    await buildNationalOsmStore({ pbfPath, outputPath })
    const db = new DatabaseSync(outputPath, { readOnly: true })
    for (const table of ['edges', 'drive_edges']) {
      assert.deepEqual(db.prepare(`SELECT from_node, to_node FROM ${table} ORDER BY from_node`).all().map(row => [row.from_node, row.to_node]),
        [[5100000003, 5100000004], [5100000004, 5100000003]], `${table} must resume after a gap without bridging it`)
    }
    db.close()
  }
  for (const corrupt of ['lat', 'lon']) {
    const pbfPath = path.join(folder, `missing-${corrupt}.pbf`)
    await fs.writeFile(pbfPath, fixture(false, {}, corrupt))
    await assert.rejects(buildNationalOsmStore({ pbfPath, outputPath: `${pbfPath}.sqlite` }), /missing latitude or longitude/)
  }
  for (const dense of [false, true]) for (const streets of ['inferred', 'verified']) for (const [name, tags, inferredBlocked, verifiedBlocked] of [
    ['raised-kerb', { kerb: 'raised' }, true, true], ['narrow', { width: '70 cm', wheelchair: 'yes' }, true, true],
    ['unknown-bollard', { barrier: 'bollard' }, false, true], ['accessible-gate', { barrier: 'gate', wheelchair: 'yes', foot: 'yes' }, false, false],
  ]) {
    const blocked = streets === 'inferred' ? inferredBlocked : verifiedBlocked
    const pbfPath = path.join(folder, `wheelchair-${streets}-${dense}-${name}.pbf`), outputPath = `${pbfPath}.sqlite`
    await fs.writeFile(pbfPath, fixture(dense, tags, null, true))
    await buildNationalOsmStore({ pbfPath, outputPath, wheelchair: true, wheelchairStreets: streets, includeDriving: false })
    const db = new DatabaseSync(outputPath, { readOnly: true })
    assert.equal(db.prepare('SELECT COUNT(*) AS n FROM edges').get().n, blocked ? 2 : 6, `${streets}: ${name}`)
    const accessibility = JSON.parse(db.prepare("SELECT value FROM metadata WHERE key='accessibility'").get().value)
    assert.equal(accessibility.profile, 'wheelchair-strict-v1')
    assert.equal(accessibility.streetEvidence, streets === 'inferred' ? 'inferred-step-free-v1' : 'wheelchair-yes-only')
    db.close()
  }
  for (const corrupt of ['delimiter', 'string']) {
    const pbfPath = path.join(folder, `bad-${corrupt}.pbf`)
    await fs.writeFile(pbfPath, fixture(true, { foot: 'no' }, corrupt))
    await assert.rejects(buildNationalOsmStore({ pbfPath, outputPath: `${pbfPath}.sqlite` }), /dense-node tags|out-of-range string-table/)
  }
  console.log('OSM node access passed: regular/dense tags, signed IDs, barriers, overrides, conditional access and malformed tags.')
} finally { await fs.rm(folder, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }) }

import assert from 'node:assert/strict'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import net from 'node:net'
import http from 'node:http'
import { spawn, execFileSync } from 'node:child_process'
import { once } from 'node:events'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

const root = path.resolve(import.meta.dirname, '..')
import { standaloneBinary as binary } from './helpers/standalone-runtime.mjs'
const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-rust-http-'))
const city = path.join(directory, 'city')
const token = 'public-synthetic-test-token'
const body = JSON.stringify({ requireTransitRide: true, diagnostics: 'trace', origin: { stopId: 'A' }, destination: { stopId: 'B' }, serviceDate: '2026-07-15', time: '07:55', maxWalkKm: .2 })
let server, port, checks = 0
const launchServer = () => spawn(binary, ['serve', '--city', city, '--port', '0', '--max-body-bytes', '1048576', '--request-timeout-ms', '250', '--query-timeout-ms', '250', '--max-connections', '4', '--max-queue', '2'], { env: { PATH: '', VIGO_API_TOKEN: token, RAYON_NUM_THREADS: '2' } })
try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(directory)
  execFileSync(process.execPath, ['public/vigo.mjs', 'build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${city}`], { cwd: root, stdio: ['ignore', 'ignore', 'pipe'] })
  server = launchServer()
  const listeningPort = () => new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error('HTTP startup timed out')), 15000)
    let text = ''
    server.stderr.on('data', data => { text += data; const m = text.match(/listening on 127\.0\.0\.1:(\d+)/); if (m) { clearTimeout(timer); resolve(Number(m[1])) } })
    server.once('exit', code => { clearTimeout(timer); reject(new Error(`Server exited ${code}: ${text}`)) })
  })
  port = await listeningPort()
  let origin = `http://127.0.0.1:${port}`
  assert.equal(execFileSync(binary, ['health', '--port', String(port)], { env: { PATH: '', VIGO_CITY: '/nonexistent' }, encoding: 'utf8', timeout: 5000 }).trim(), 'ready')
  assert.equal(execFileSync(binary, ['health'], { env: { PATH: '', PORT: String(port) }, encoding: 'utf8', timeout: 5000 }).trim(), 'ready')
  checks += 2
  const headers = { authorization: `Bearer ${token}`, 'content-type': 'application/json' }
  const post = () => fetch(`${origin}/v1/route`, { method: 'POST', headers, body })
  const health = () => fetch(`${origin}/healthz`)
  async function raw(request) {
    const socket = net.connect(port, '127.0.0.1')
    const response = new Promise((resolve, reject) => {
      let text = ''
      socket.setTimeout(5000, () => { socket.destroy(); reject(new Error('Raw HTTP timed out')) })
      socket.setEncoding('utf8').on('data', data => { text += data })
      socket.on('end', () => resolve(text))
      socket.on('error', reject)
    })
    await once(socket, 'connect')
    // This helper collects until EOF. Pipelined tests supply their own final close.
    socket.write(/\r\nConnection:/i.test(request) ? request : request.replace('\r\n', '\r\nConnection: close\r\n'))
    return response
  }
  const prefix = `POST /v1/route HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer ${token}\r\n`
  async function status(request, expected) {
    const r = await raw(request)
    assert.equal(Number(r.match(/^HTTP\/1\.1 (\d+)/)?.[1]), expected, r.slice(0, 400)); checks++
    return r
  }
  // A retained reader must preserve both framing and bytes already read
  // from the next request. Explicit close terminates this pipelined pair.
  const pair = await raw(prefix + `Transfer-Encoding: chunked\r\n\r\n${body.length.toString(16)}\r\n${body}\r\n0\r\n\r\nGET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n`)
  assert.equal(pair.match(/HTTP\/1\.1 200 OK/g)?.length, 2)
  assert.match(pair, /Connection: keep-alive/i); checks++
  // A short upload deadline applies once a request begins. A client can
  // pause longer than that between two complete requests on one connection.
  const agent = new http.Agent({ keepAlive: true, maxSockets: 1 })
  const pooledHealth = () => new Promise((resolve, reject) => {
    http.get(`${origin}/healthz`, { agent }, response => {
      const result = [response.statusCode, response.socket.localPort, response.headers['keep-alive']]
      response.on('end', () => resolve(result)).on('error', reject).resume()
    }).on('error', reject)
  })
  try {
    const [status, socket, hint] = await pooledHealth()
    assert.equal(status, 200)
    assert.equal(hint, 'timeout=4, max=99')
    await new Promise(resolve => setTimeout(resolve, 400))
    assert.deepEqual(await pooledHealth(), [200, socket, 'timeout=4, max=98'])
    checks++
  } finally {
    agent.destroy()
  }
  const packedRequest = { origins: [{ stopId: 'A' }], destinations: [{ stopId: 'B' }, { stopId: 'A' }],
    serviceDate: '2026-07-15', time: '07:55', maxWalkKm: .2 }
  const matrix = async options => (await fetch(`${origin}/v1/matrix`, { method: 'POST', headers,
    body: JSON.stringify({ ...packedRequest, ...options }) })).json()
  const rows = await matrix({})
  const packed = await matrix({ arrayEncoding: 'base64' })
  assert.equal(rows.schema, 'vigo.matrix.v1')
  assert.equal(packed.arrayEncoding, 'i32le-base64')
  const seconds = Buffer.from(packed.durationsSeconds, 'base64')
  assert.equal(seconds.byteLength, 8)
  assert.deepEqual([seconds.readInt32LE(0), seconds.readInt32LE(4)], rows.durationsSeconds[0].map(x => x ?? -1))
  assert.equal(rows.meta.queryFingerprint, packed.meta.queryFingerprint)
  assert.equal(rows.meta.assumptionsFingerprint, packed.meta.assumptionsFingerprint); checks++
  const comparison = await fetch(`${origin}/v1/compare`, { method: 'POST', headers,
    body: JSON.stringify({ before: rows, after: packed }) })
  assert.equal(comparison.status, 200)
  const delta = await comparison.json()
  assert.equal(delta.counts.faster, 0); assert.equal(delta.counts.slower, 0)
  assert.equal(delta.counts.newlyReachable, 0); assert.equal(delta.counts.noLongerReachable, 0)
  assert.equal(delta.counts.unchanged, rows.durationsSeconds.flat().filter(x => x !== null).length); checks++
  const openapi = await fetch(`${origin}/docs/openapi.json`, { headers: { 'accept-encoding': 'gzip' } })
  assert.equal(openapi.headers.get('content-encoding'), 'gzip')
  assert.equal((await openapi.json()).openapi.slice(0, 2), '3.'); checks++
  const plain = await fetch(`${origin}/docs/openapi.json`, { headers: { 'accept-encoding': 'gzip;q=0, *;q=1' } })
  assert.equal(plain.headers.get('content-encoding'), null)
  await plain.arrayBuffer(); checks++
  assert.equal((await post()).status, 200); checks++
  const simulation = await fetch(`${origin}/v1/route`, { method: 'POST', headers,
    body: JSON.stringify({ origin: { stopId: 'A' }, destination: { stopId: 'B' }, serviceDate: '2026-07-15',
      maxWalkKm: .01, requireTransitRide: true, monteCarlo: { startMinutes: 480, endMinutes: 483, seed: 42, percentiles: [50] } }) })
  assert.equal(simulation.status, 200)
  const distribution = await simulation.json()
  assert.equal(distribution.schema, 'vigo.distribution.v1')
  assert.equal(distribution.sampling.sampleCount, 3)
  assert.equal(distribution.layout.origins.length, 1)
  checks++
  for (const arrivalBufferMinutes of [5, 6]) {
    const response = await fetch(`${origin}/v1/route`, { method: 'POST', headers,
      body: JSON.stringify({ ...JSON.parse(body), time: '08:35', timePreference: 'arrive_by', arrivalBufferMinutes }) })
    assert.equal(response.status, 200)
    const plan = (await response.json()).trace
    assert.equal(plan.status, arrivalBufferMinutes === 5 ? 'ready' : 'blocked')
    assert.equal(plan.diagnostics.timeReserves.planningArrivalMinutes, 515 - arrivalBufferMinutes)
    assert.equal(plan.diagnostics.timeReserves.calibratedProbability, false)
    checks++
  }
  const invalidReserve = await fetch(`${origin}/v1/route`, { method: 'POST', headers,
    body: JSON.stringify({ ...JSON.parse(body), arrivalBufferMinutes: 5 }) })
  assert.equal(invalidReserve.status, 400); checks++
  await status(prefix + `Content-Length: ${body.length}\r\nContent-Length: ${body.length}\r\n\r\n${body}`, 400)
  await status(prefix + `Content-Length: ${body.length}\r\nTransfer-Encoding: chunked\r\n\r\n${body}`, 400)
  await status(prefix + 'Content-Length: 1048577\r\n\r\n', 413)
  await status(prefix + 'Transfer-Encoding: chunked\r\n\r\n100001\r\n', 413)
  await status(prefix + 'Transfer-Encoding: chunked\r\n\r\nQ\r\n', 400)
  const chunked = await status(prefix + `Transfer-Encoding: chunked\r\n\r\n${body.length.toString(16)}\r\n${body}\r\n0\r\n\r\n`, 200)
  assert.equal(JSON.parse(chunked.split('\r\n\r\n')[1]).trace.arrivalMinutes, 510)
  await status(prefix + `X-Oversized: ${'a'.repeat(17000)}\r\n\r\n`, 431)
  const slow = raw(prefix + 'Content-Length: 1000\r\n\r\n{')
  assert.equal((await health()).status, 200, 'A slow body must not block health'); checks++
  assert.match(await slow, /^HTTP\/1\.1 408 /); checks++
  const afterBodyTimeout = await post()
  assert.equal(afterBodyTimeout.status, 200, 'Body timeout must not poison routing')
  await afterBodyTimeout.arrayBuffer()
  checks++
  const liveInfo = await fetch(`${origin}/v1/info`, { headers })
  assert.equal(liveInfo.status, 200)
  assert((await liveInfo.json()).memory)
  checks++
  if (process.platform !== 'win32') {
    const stopped = Number(execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim())
    process.kill(stopped, 'SIGSTOP')
    const pending = fetch(`${origin}/v1/route`, { method: 'POST', headers,
      body: JSON.stringify({ ...JSON.parse(body), id: 'cancel-test' }) })
    let accepted = false
    for (let n = 0; n < 20 && !accepted; n++) {
      const cancel = await fetch(`${origin}/v1/requests/cancel-test`, { method: 'DELETE', headers })
      accepted = cancel.status === 202
      await cancel.arrayBuffer()
      if (!accepted) await new Promise(resolve => setTimeout(resolve, 5))
    }
    assert(accepted, 'Named request must be cancelable')
    const canceled = await pending
    assert.equal(canceled.status, 499)
    const cancellation = await canceled.json()
    assert.equal(cancellation.error.code, 'query_canceled')
    const cancellationRecoveredBy = Date.now() + 5000
    while ((await fetch(`${origin}/readyz`)).status !== 200) {
      assert(Date.now() < cancellationRecoveredBy); await new Promise(resolve => setTimeout(resolve, 25))
    }
    if (cancellation.error.message.includes('worker discarded')) {
      assert.throws(() => process.kill(stopped, 0), { code: 'ESRCH' })
    } else {
      // Cancellation can win before dispatch. No native work ran, so keeping
      // the worker is correct; resume the child this test deliberately stopped.
      assert.equal(cancellation.error.message, 'Query canceled')
      process.kill(stopped, 'SIGCONT')
    }
    checks += 3
    // Stop only the child of the exact server this test created. A deadline
    // must terminate actual native work, replace the worker, and recover.
    const children = execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim().split(/\s+/).map(Number)
    assert.equal(children.length, 1)
    const worker = children[0]
    process.kill(worker, 'SIGSTOP')
    const overload = await Promise.allSettled(Array.from({ length: 7 }, async () => {
      const response = await post()
      await response.arrayBuffer()
      return response.status
    }))
    // Four connections can enter HTTP handling. Excess connections are closed
    // before their bodies are read; macOS can report that close as a TCP reset
    // instead of delivering the best-effort 503. This allowance is confined to
    // the three excess connections, never normal requests or queue timeouts.
    const refused = overload.filter(reply => reply.status === 'rejected')
    assert(refused.length <= 3, 'Admitted connections must return HTTP responses')
    for (const reply of refused) assert.match(reply.reason?.cause?.code ?? '', /^(ECONNRESET|UND_ERR_SOCKET)$/)
    const replies = overload.filter(reply => reply.status === 'fulfilled').map(reply => reply.value)
    assert(replies.every(status => [200, 503, 504].includes(status)), 'Unexpected overload HTTP response')
    assert(replies.includes(503), 'Full connection/query capacity must reject work')
    assert(replies.includes(504), 'Stalled worker must time out')
    checks += 3
    // The HTTP deadline can answer 504 before the supervisor discards the
    // stopped worker. Wait for the reap itself, or replacing the server below
    // would orphan a stopped worker instead of testing its cleanup.
    const reapedBy = Date.now() + 5000
    while (true) {
      try { process.kill(worker, 0) } catch (error) { if (error.code === 'ESRCH') break; throw error }
      assert(Date.now() < reapedBy, 'Timed-out process must be reaped'); await new Promise(resolve => setTimeout(resolve, 25))
    }
    const firstRecovery = Date.now() + 5000
    while ((await fetch(`${origin}/readyz`)).status !== 200) {
      assert(Date.now() < firstRecovery); await new Promise(resolve => setTimeout(resolve, 25))
    }
    // Worker readiness does not mean the overload queue has drained. Isolate
    // pipe backpressure from admission pressure with a fresh, ready server.
    server.kill(); await once(server, 'exit')
    server = launchServer()
    port = await listeningPort()
    origin = `http://127.0.0.1:${port}`
    const nextWorker = Number(execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim())
    process.kill(nextWorker, 'SIGSTOP')
    const large = JSON.stringify({ ...JSON.parse(body), origin: { stopId: 'A', name: 'x'.repeat(512 * 1024) } })
    const stalled = await fetch(`${origin}/v1/route`, { method: 'POST', headers, body: large, signal: AbortSignal.timeout(5000) })
    assert.equal(stalled.status, 504, `Deadline must cover a full worker input pipe: ${await stalled.text()}`); checks++
    const recoveredBy = Date.now() + 5000
    while ((await fetch(`${origin}/readyz`)).status !== 200) {
      assert(Date.now() < recoveredBy); await new Promise(resolve => setTimeout(resolve, 25))
    }
    assert.equal((await post()).status, 200); checks++
    const idleWorker = Number(execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim())
    process.kill(idleWorker, 'SIGKILL')
    const restartedBy = Date.now() + 5000
    while (true) {
      let replacement = ''
      try { replacement = execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim() } catch {}
      if (replacement && Number(replacement) !== idleWorker && (await fetch(`${origin}/readyz`)).status === 200) break
      assert(Date.now() < restartedBy, 'Idle crash must recover without a query'); await new Promise(resolve => setTimeout(resolve, 25))
    }
    assert.equal((await post()).status, 200); checks++
    const deadline = Date.now() + 5000
    while (true) {
      if ((await fetch(`${origin}/readyz`)).status === 200) break
      assert(Date.now() < deadline, 'Replacement worker did not become ready')
      await new Promise(resolve => setTimeout(resolve, 25))
    }
    const recovered = await post()
    assert.equal(recovered.status, 200)
    assert.equal((await recovered.json()).trace.arrivalMinutes, 510)
    assert.throws(() => process.kill(worker, 0), { code: 'ESRCH' }, 'Timed-out process must be reaped')
    checks += 2
  }
  // Reserved connections keep health, readiness, status and cancellation
  // answering while data requests fill --max-connections, and a client that
  // disconnects cancels its query long before the query deadline.
  server.kill(); await once(server, 'exit')
  server = spawn(binary, ['serve', '--city', city, '--port', '0', '--request-timeout-ms', '5000', '--query-timeout-ms', '20000', '--max-connections', '4', '--max-queue', '2'],
    { env: { PATH: '', VIGO_API_TOKEN: token, RAYON_NUM_THREADS: '2' } })
  port = await listeningPort()
  {
    const local = `http://127.0.0.1:${port}`
    const holders = []
    // A probe that wins a slot runs a query; a cold worker would make it slow.
    const readyBy = Date.now() + 15000
    while ((await fetch(`${local}/readyz`)).status !== 200) {
      assert(Date.now() < readyBy, 'Worker did not become ready'); await new Promise(resolve => setTimeout(resolve, 25))
    }
    try {
      // Uploads that never finish keep their data slots.
      const hold = async () => {
        const socket = net.connect(port, '127.0.0.1')
        const state = { reply: '', closed: false }
        socket.on('error', error => { state.error = error.code ?? error.message })
        socket.setEncoding('utf8').on('data', data => { state.reply += data })
        socket.on('close', () => { state.closed = true })
        holders.push(socket)
        await once(socket, 'connect')
        socket.write(prefix + 'Content-Length: 1000\r\n\r\n{')
        return state
      }
      const held = []
      for (let n = 0; n < 4; n++) held.push(await hold())
      // A holder owns its slot once the server has parsed its headers, not
      // when its socket connects. Until then a probe may win a slot, so the
      // probe is a malformed body: admitted, it fails at once with 400. A
      // probe holding the last slot gets a holder refused, and that holder
      // is replaced.
      const started = Date.now()
      const saturatedBy = started + 3000
      const holding = () => JSON.stringify(held.map(state => ({ ...state, reply: state.reply.slice(0, 120) })))
      let replaced = 0
      for (let probes = 1; ; probes++) {
        for (let n = 0; n < held.length; n++) {
          if (held[n].closed) {
            held[n] = await hold()
            replaced++
          }
        }
        const reply = await raw(prefix + 'Content-Length: 1\r\n\r\n{')
        if (/^HTTP\/1\.1 503 /.test(reply) && reply.includes('Connection capacity reached')) break
        assert(/^HTTP\/1\.1 400 /.test(reply), `An admitted malformed probe must fail fast: ${reply.slice(0, 200)}`)
        assert(Date.now() < saturatedBy, `Data requests must be bounded by --max-connections: ${probes} probes admitted over ${Date.now() - started} ms, ${replaced} holders replaced; holders ${holding()}`)
      }
      const refused = await raw(prefix + `Content-Length: ${body.length}\r\n\r\n${body}`)
      assert(/^HTTP\/1\.1 503 /.test(refused) && refused.includes('Connection capacity reached'), `Data requests must be bounded by --max-connections: ${refused.slice(0, 200)}`)
      assert.equal((await fetch(`${local}/healthz`)).status, 200)
      assert.equal((await fetch(`${local}/readyz`)).status, 200)
      assert.equal((await fetch(`${local}/v1/capabilities`, { headers })).status, 200)
      assert.equal((await fetch(`${local}/v1/requests/unknown`, { method: 'DELETE', headers })).status, 404)
      checks += 2
    } finally {
      for (const socket of holders) socket.destroy()
    }
    if (process.platform !== 'win32') {
      const workerPid = () => Number(execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim())
      const ready = async () => {
        const by = Date.now() + 5000
        while ((await fetch(`${local}/readyz`)).status !== 200) {
          assert(Date.now() < by, 'Worker must recover'); await new Promise(resolve => setTimeout(resolve, 25))
        }
      }
      await ready()
      // The same id is refused (409) while a request with it is active.
      // A probe that wins the race would wait behind the stopped worker; its
      // timeout disconnects it, which cancels it and frees the id again.
      const active = async id => {
        try {
          const probe = await fetch(`${local}/v1/route`, { method: 'POST', headers, body: JSON.stringify({ ...JSON.parse(body), id }), signal: AbortSignal.timeout(1000) })
          await probe.arrayBuffer()
          return probe.status === 409
        } catch { return false }
      }
      const send = async id => {
        const socket = net.connect(port, '127.0.0.1')
        socket.on('error', () => {})
        await once(socket, 'connect')
        const request = JSON.stringify({ ...JSON.parse(body), id })
        socket.write(prefix + `Content-Length: ${request.length}\r\n\r\n${request}`)
        await new Promise(resolve => setTimeout(resolve, 100))
        const registeredBy = Date.now() + 3000
        while (!(await active(id))) {
          assert(Date.now() < registeredBy, `${id} was not admitted`); await new Promise(resolve => setTimeout(resolve, 10))
        }
        return socket
      }
      // Running: the stopped worker holds the query; closing its client stops
      // and replaces that worker instead of waiting 20 s for the deadline.
      const stalled = workerPid()
      process.kill(stalled, 'SIGSTOP')
      const running = await send('disconnect-running')
      await new Promise(resolve => setTimeout(resolve, 300)) // let the idle supervisor hand it to the worker
      const disconnectedAt = Date.now()
      running.destroy()
      while (true) {
        try { process.kill(stalled, 0) } catch (error) { if (error.code === 'ESRCH') break; throw error }
        assert(Date.now() - disconnectedAt < 5000, 'A disconnected client must stop its running query'); await new Promise(resolve => setTimeout(resolve, 25))
      }
      await ready()
      checks++
      // Queued: behind a held query, a disconnected client's request leaves
      // the active set at once, without waiting for the worker or a deadline.
      const held = workerPid()
      process.kill(held, 'SIGSTOP')
      const holder = await send('disconnect-holder')
      await new Promise(resolve => setTimeout(resolve, 300))
      const queued = await send('disconnect-queued')
      const queuedAt = Date.now()
      queued.destroy()
      while ((await fetch(`${local}/v1/requests/disconnect-queued`, { method: 'DELETE', headers })).status !== 404) {
        assert(Date.now() - queuedAt < 2000, 'A disconnected queued request must be canceled'); await new Promise(resolve => setTimeout(resolve, 10))
      }
      try { process.kill(held, 0) } catch { assert.fail('Canceling a queued request must not stop the running worker') }
      // Readiness stays true until the server notices this disconnect, and
      // it marks itself unready before it discards the held worker. Waiting
      // for that worker to be reaped makes the readiness check below current.
      const releasedAt = Date.now()
      holder.destroy()
      while (true) {
        try { process.kill(held, 0) } catch (error) { if (error.code === 'ESRCH') break; throw error }
        assert(Date.now() - releasedAt < 5000, 'A disconnected client must stop its held query'); await new Promise(resolve => setTimeout(resolve, 25))
      }
      await ready()
      const afterDisconnects = await fetch(`${local}/v1/route`, { method: 'POST', headers, body })
      assert.equal(afterDisconnects.status, 200, `A ready server must route after disconnects: ${await afterDisconnects.clone().text()}`); await afterDisconnects.arrayBuffer()
      checks += 2
    }
  }
  // Aggregate admission must reject large uploads before 100 Continue, and
  // closing them must release capacity. No large test buffers are allocated.
  server.kill(); await once(server, 'exit')
  server = spawn(binary, ['serve', '--city', city, '--port', '0', '--request-timeout-ms', '3000', '--max-connections', '16'],
    { env: { PATH: '', VIGO_API_TOKEN: token, RAYON_NUM_THREADS: '2' } })
  port = await listeningPort()
  const uploads = []
  try {
    for (let n = 0; n < 7; n++) {
      const socket = net.connect(port, '127.0.0.1')
      uploads.push(socket)
      socket.on('error', () => {})
      await once(socket, 'connect')
      const continued = once(socket, 'data')
      socket.write(prefix + 'Content-Length: 8388608\r\nExpect: 100-continue\r\n\r\n')
      assert.match(String((await continued)[0]), /^HTTP\/1\.1 100 Continue/)
    }
    await status(prefix + 'Content-Length: 8388608\r\nExpect: 100-continue\r\n\r\n', 503)
    const healthy = await fetch(`http://127.0.0.1:${port}/healthz`)
    assert.equal(healthy.status, 200); await healthy.arrayBuffer(); checks++
  } finally {
    for (const socket of uploads) socket.destroy()
  }
  // Wait for the closed sockets to be observed, then exercise pretty JSON and
  // escaped strings through the encoded worker handoff.
  await new Promise(resolve => setTimeout(resolve, 50))
  const pretty = JSON.stringify({ ...JSON.parse(body), origin: { stopId: 'A', name: 'A \"quoted\" \\ stop\nnext' } }, null, 2)
  const formatted = await fetch(`http://127.0.0.1:${port}/v1/route?includeGeometry=false&includeIntermediateStops=false`, { method: 'POST', headers, body: pretty })
  assert.equal(formatted.status, 200)
  const reply = await formatted.json()
  assert.equal(reply.trace.arrivalMinutes, 510)
  assert(reply.journey.legs.every(leg => !Object.hasOwn(leg, 'intermediateStops')))
  const conflicting = await fetch(`http://127.0.0.1:${port}/v1/route?includeIntermediateStops=false`, {
    method: 'POST', headers, body: JSON.stringify({ ...JSON.parse(body), includeIntermediateStops: true }),
  })
  assert.equal(conflicting.status, 400)
  await conflicting.arrayBuffer()
  checks += 3
  await status(prefix + 'Content-Length: 8388608\r\nExpect: 100-continue\r\n\r\n', 100)
  // With a token, Host and Origin are not policed; the bearer token is the boundary.
  await status(`GET /v1/capabilities HTTP/1.1\r\nHost: rebound.example\r\nOrigin: http://rebound.example\r\nAuthorization: Bearer ${token}\r\n\r\n`, 200)
  await status('GET /v1/capabilities HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n', 401)

  // Without a token, a loopback service accepts only requests addressed to a
  // loopback name and browser requests from its own origin (DNS rebinding and
  // cross-site requests). Health and the static guide stay public.
  server.kill(); await once(server, 'exit')
  const serverStderr = () => { let text = ''; server.stderr.on('data', data => { text += data }); return () => text }
  server = spawn(binary, ['serve', '--city', city, '--port', '0', '--request-timeout-ms', '3000'], { env: { PATH: '', RAYON_NUM_THREADS: '2' } })
  port = await listeningPort()
  const local = `127.0.0.1:${port}`
  const get = (target, extra = '') => `GET ${target} HTTP/1.1\r\nHost: ${local}\r\n${extra}\r\n`
  const forbidden = await status(`GET /v1/capabilities HTTP/1.1\r\nHost: rebound.example:${port}\r\n\r\n`, 403)
  assert.equal(JSON.parse(forbidden.split('\r\n\r\n')[1]).error.code, 'forbidden')
  await status(`GET /v1/capabilities HTTP/1.1\r\nHost: 127.0.0.2:${port}\r\n\r\n`, 403)
  await status('GET /v1/capabilities HTTP/1.0\r\n\r\n', 403)
  await status(get('/v1/capabilities'), 200)
  await status(`GET /v1/capabilities HTTP/1.1\r\nHost: localhost:${port}\r\n\r\n`, 200)
  await status(`GET /v1/capabilities HTTP/1.1\r\nHost: [::1]:${port}\r\n\r\n`, 200)
  await status(get('/v1/capabilities', `Origin: http://${local}\r\n`), 200)
  await status(get('/v1/capabilities', 'Origin: http://rebound.example\r\n'), 403)
  await status(get('/v1/capabilities', 'Origin: null\r\n'), 403)
  await status(get('/v1/capabilities', `Origin: http://localhost:${port}\r\n`), 403)
  await status(get('/v1/capabilities', `Origin: http://${local}\r\nOrigin: http://${local}\r\n`), 400)
  await status(`POST /v1/route HTTP/1.1\r\nHost: ${local}\r\nOrigin: http://rebound.example\r\nContent-Type: text/plain\r\nContent-Length: ${body.length}\r\n\r\n${body}`, 403)
  await status(`GET /healthz HTTP/1.1\r\nHost: rebound.example\r\nOrigin: http://rebound.example\r\n\r\n`, 200)
  await status(`GET /readyz HTTP/1.1\r\nHost: rebound.example\r\n\r\n`, 200)
  const localRoute = await fetch(`http://${local}/v1/route`, { method: 'POST', headers: { 'content-type': 'application/json' }, body })
  assert.equal(localRoute.status, 200); await localRoute.arrayBuffer(); checks++

  if (process.platform !== 'win32') {
    // A failed worker start keeps readiness at 503, is logged once per failure
    // streak and is retried with backoff until the City returns.
    const stderrText = serverStderr()
    const moved = `${city}-moved`
    fs.renameSync(city, moved)
    const idle = Number(execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim())
    process.kill(idle, 'SIGKILL')
    const failingBy = Date.now() + 5000
    while ((await fetch(`http://${local}/readyz`)).status !== 503) {
      assert(Date.now() < failingBy, 'Readiness must report a missing worker'); await new Promise(resolve => setTimeout(resolve, 25))
    }
    await new Promise(resolve => setTimeout(resolve, 1500))
    assert.equal((await fetch(`http://${local}/readyz`)).status, 503); checks++
    const unavailableStarted = Date.now()
    const unavailable = await fetch(`http://${local}/v1/route`, { method: 'POST', headers: { 'content-type': 'application/json' }, body })
    assert.equal(unavailable.status, 503); await unavailable.arrayBuffer(); checks++
    assert(Date.now() - unavailableStarted < 1000, 'Recovering workers must reject new work promptly')
    assert.equal(stderrText().match(/City worker failed to start/g)?.length, 1, stderrText()); checks++
    fs.renameSync(moved, city)
    const restoredBy = Date.now() + 20000
    while ((await fetch(`http://${local}/readyz`)).status !== 200) {
      assert(Date.now() < restoredBy, 'Worker must recover after its City returns'); await new Promise(resolve => setTimeout(resolve, 50))
    }
    assert.match(stderrText(), /City worker recovered after \d+ failed starts/); checks++
    const restoredRoute = await fetch(`http://${local}/v1/route`, { method: 'POST', headers: { 'content-type': 'application/json' }, body })
    assert.equal(restoredRoute.status, 200); await restoredRoute.arrayBuffer(); checks++

    // Descriptor exhaustion must fail individual accepts, not stop the
    // service. Hold idle connections past a low descriptor limit, then release.
    server.kill(); await once(server, 'exit')
    // The shell script is constant; the engine and City paths reach it as variables.
    server = spawn('/bin/sh', ['-c', 'ulimit -n 48 && exec "$CHECK_VIGO_BINARY" serve --city "$CHECK_VIGO_CITY" --port 0 --request-timeout-ms 60000 --max-connections 128'],
      { env: { PATH: '', RAYON_NUM_THREADS: '2', CHECK_VIGO_BINARY: binary, CHECK_VIGO_CITY: city } })
    const exhaustedStderr = serverStderr()
    port = await listeningPort()
    const idleSockets = []
    try {
      for (let n = 0; n < 64; n++) {
        const socket = net.connect(port, '127.0.0.1')
        socket.on('error', () => {})
        idleSockets.push(socket)
        await once(socket, 'connect')
        socket.write('GET /healthz HTTP/1.1\r\n')
      }
      const exhaustedBy = Date.now() + 5000
      while (!/HTTP accept failed/.test(exhaustedStderr())) {
        assert(Date.now() < exhaustedBy, `Expected an accept failure: ${exhaustedStderr()}`); await new Promise(resolve => setTimeout(resolve, 25))
      }
      assert.equal(server.exitCode, null, 'Accept failures must not stop the server'); checks++
    } finally {
      for (const socket of idleSockets) socket.destroy()
    }
    const acceptRecoveredBy = Date.now() + 5000
    while (true) {
      const reply = await fetch(`http://127.0.0.1:${port}/healthz`).then(r => r.status, () => 0)
      if (reply === 200) break
      assert(Date.now() < acceptRecoveredBy, 'Service must accept again after descriptors free'); await new Promise(resolve => setTimeout(resolve, 25))
    }
    assert.equal(exhaustedStderr().match(/HTTP accept failed/g)?.length, 1, exhaustedStderr()); checks++
    assert.equal(server.exitCode, null); checks++
  }

  // A hard-killed server must not leave its worker holding the City: the
  // worker ends when its input closes even while it is still warming up,
  // and on Windows a Job Object ends it with the server. Kill the server the
  // moment it listens, while VIGO_PREPARE warm-up is running.
  server.kill(); await once(server, 'exit')
  const killedCity = path.join(directory, 'killed-city')
  fs.cpSync(city, killedCity, { recursive: true })
  server = spawn(binary, ['serve', '--city', killedCity, '--port', '0', '--workers', '2'], { env: { PATH: '', RAYON_NUM_THREADS: '2', VIGO_PREPARE: 'all' } })
  port = await listeningPort()
  const workers = process.platform === 'win32' ? [] : execFileSync('pgrep', ['-P', String(server.pid)], { encoding: 'utf8' }).trim().split(/\s+/).map(Number)
  if (process.platform !== 'win32') assert.equal(workers.length, 2)
  server.kill('SIGKILL'); await once(server, 'exit')
  const alive = pid => { try { process.kill(pid, 0); return true } catch (error) { return error.code === 'EPERM' } }
  const workerGoneBy = Date.now() + 3000
  while (workers.some(alive)) {
    assert(Date.now() < workerGoneBy, 'A worker must end when its server is killed'); await new Promise(resolve => setTimeout(resolve, 10))
  }
  fs.rmSync(killedCity, { recursive: true, maxRetries: 10, retryDelay: 50 })
  assert(!fs.existsSync(killedCity)); checks++

  // Node's NativeRuntime streams end the same way when their parent goes:
  // closing input during warm-up ends the stream, and a request already
  // sent is still answered first.
  for (const requests of ['', `${JSON.stringify({ kind: 'route', id: 'last', ...JSON.parse(body) })}\n`]) {
    const stream = spawn(binary, ['stream', '--city', city], { env: { PATH: '', RAYON_NUM_THREADS: '2', VIGO_PREPARE: 'all' }, stdio: ['pipe', 'pipe', 'ignore'] })
    let output = ''
    stream.stdout.on('data', data => { output += data })
    stream.stdin.end(requests)
    const streamEndedBy = setTimeout(() => stream.kill('SIGKILL'), 3000)
    const [code, signal] = await once(stream, 'exit')
    clearTimeout(streamEndedBy)
    assert.equal(signal, null, 'A stream must end when its input closes'); assert.equal(code, 0)
    assert.equal(output.trim().split('\n').filter(Boolean).length, requests ? 1 : 0, output)
    if (requests) assert.equal(JSON.parse(output).id, 'last')
    checks++
  }
  console.log(`Standalone HTTP checks passed (${checks} checks: framing, slow bodies, bounds, local Host/Origin policy, accept failures, worker termination and recovery, worker and stream lifetime).`)
} finally {
  if (server && server.exitCode === null && server.signalCode === null) { server.kill(); await once(server, 'exit') }
  fs.rmSync(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}

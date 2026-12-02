import assert from 'node:assert/strict'
import crypto from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { spawn, spawnSync } from 'node:child_process'
import { once } from 'node:events'
import { setTimeout as delay } from 'node:timers/promises'
import { writeCliFixtureInputs } from './helpers/cli-fixture-inputs.mjs'

const cli = process.env.VIGO_CLI_PATH ? path.resolve(process.env.VIGO_CLI_PATH) : path.resolve(import.meta.dirname, '../public/vigo.mjs')
const executable = cli.endsWith('.mjs') ? process.execPath : cli
const prefix = cli.endsWith('.mjs') ? [cli] : []
// vigo.mjs starts the engine as its child; the engine compiles in a worker.
const wrapped = prefix.length > 0
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'vigo-city-interruption-'))
const output = path.join(root, 'city')
const hostTag = crypto.createHash('sha256').update(os.hostname()).digest('hex').slice(0, 8)
const leftovers = () => fs.readdirSync(root).filter(name => name.startsWith('.city.vigo-'))
const building = () => leftovers().filter(name => name.startsWith('.city.vigo-building-'))

async function waitFor(condition, label, timeoutMs = 60_000) {
  const deadline = Date.now() + timeoutMs
  while (!condition()) {
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${label}.`)
    await delay(5)
  }
}

try {
  const { gtfsPath, osmPath } = await writeCliFixtureInputs(root)
  const buildArguments = [...prefix, 'build', `--gtfs=${gtfsPath}`, `--osm=${osmPath}`, `--output=${output}`]
  const build = (...extra) => {
    const result = spawnSync(executable, [...buildArguments, ...extra], { encoding: 'utf8' })
    assert.equal(result.status, 0, result.stderr)
    return result
  }
  // Start a build and return it once its worker is compiling. The worker
  // names its staging directory after its own process ID.
  const startBuild = async (...extra) => {
    const child = spawn(executable, [...buildArguments, ...extra], { stdio: ['ignore', 'ignore', 'ignore'] })
    const closed = once(child, 'close')
    await waitFor(() => building().length > 0, 'the staging directory')
    return { child, closed, worker: Number(building()[0].split('-').at(-2)) }
  }
  const published = () => fs.existsSync(path.join(output, 'network.json'))

  // Signals go straight to the worker: it is still compiling, so it cannot
  // publish first. Windows ends a process without running its handlers, so
  // only SIGKILL applies there.
  if (process.platform !== 'win32') {
    for (const signal of ['SIGINT', 'SIGTERM']) {
      const { closed, worker } = await startBuild()
      process.kill(worker, signal)
      const [code, received] = await closed
      assert.deepEqual([code, received], [null, signal], 'The build must report the signal that stopped it.')
      assert.deepEqual(leftovers(), [], `${signal} must remove the unpublished build.`)
      assert(!fs.existsSync(output), `${signal} must not publish a City.`)
    }

    if (wrapped) {
      // The engine ends with the process that started it, as if interrupted.
      const { child, closed } = await startBuild()
      child.kill('SIGKILL')
      await closed
      await waitFor(() => leftovers().length === 0, 'the engine to remove the unpublished build')
      assert(!fs.existsSync(output), 'A build whose parent ended must not publish a City.')

      // A signal to the parent reaches the engine a little later, so the
      // build may publish first; its exit status then says so.
      const forwarded = await startBuild()
      forwarded.child.kill('SIGTERM')
      const [code, received] = await forwarded.closed
      await waitFor(() => leftovers().length === 0, 'the build to finish')
      if (received === null) {
        assert.equal(code, 0)
        assert(published(), 'Exit 0 means the City was published.')
        fs.rmSync(output, { recursive: true })
      } else {
        assert.equal(received, 'SIGTERM')
        assert(!fs.existsSync(output), 'An interrupted build must not publish a City.')
      }
    }
  }

  // A worker killed outright cannot clean up; the build does it for it.
  const killed = await startBuild()
  process.kill(killed.worker, 'SIGKILL')
  const [, killedBy] = await killed.closed
  if (process.platform !== 'win32') assert.equal(killedBy, 'SIGKILL')
  assert.deepEqual(leftovers(), [], 'The build must remove what its killed worker left.')
  assert(!fs.existsSync(output))

  // What a crash of the whole build leaves is swept by the next one.
  const { pid: goneOwner } = spawnSync(process.execPath, ['-e', ''])
  fs.mkdirSync(path.join(root, `.city.vigo-building-${hostTag}-${goneOwner}-1`))
  build()
  assert.deepEqual(leftovers(), [])
  const manifest = fs.readFileSync(path.join(output, 'network.json'))

  // An interrupted replacement keeps the published City.
  if (process.platform !== 'win32') {
    const { closed, worker } = await startBuild('--replace')
    process.kill(worker, 'SIGTERM')
    assert.deepEqual(await closed, [null, 'SIGTERM'])
    assert.deepEqual(leftovers(), [])
    assert.deepEqual(fs.readFileSync(path.join(output, 'network.json')), manifest)
  }

  // A query heals a City that lost its path between the two publishing renames.
  fs.renameSync(output, path.join(root, `.city.vigo-previous-${hostTag}-${goneOwner}-1`))
  const inspected = spawnSync(executable, [...prefix, 'inspect', `--city=${output}`], { encoding: 'utf8' })
  assert.equal(inspected.status, 0, inspected.stderr)
  assert.match(inspected.stderr, /restored .* after an interrupted replacement/)
  assert.deepEqual(fs.readFileSync(path.join(output, 'network.json')), manifest)
  assert.deepEqual(leftovers(), [])

  // Without such a copy a missing City is still an ordinary error.
  const missing = spawnSync(executable, [...prefix, 'inspect', `--city=${path.join(root, 'absent')}`], { encoding: 'utf8' })
  assert.equal(missing.status, 2)
  assert.match(missing.stderr, /incomplete/)

  console.log('Interrupted City builds passed.')
} finally {
  fs.rmSync(root, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}

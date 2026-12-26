import { createRoot } from 'react-dom/client'
import { flushSync } from 'react-dom'
import App from '../../src/App'
import { emptyCityProject } from '../../src/app/projectState'
import '../../src/App.css'
import '../../src/index.css'

const requests = []
const store = { schemaVersion: 'vigo.routing.store.v4', status: 'ready', routingEligibility: 'exact', fileName: 'test.sqlite', bytes: 10, connectionCount: 20, builtAt: '2026-01-01' }
const project = { ...emptyCityProject(), id: 'test-city', name: 'Test City', region: 'Synthetic fixture', routingStore: store,
  summary: { feeds: 2, routes: 2, stops: 4, transferCandidates: 0, qualityScore: 100 }, osmStreetIndex: { status: 'ready', bytes: 10, builtAt: '2026-01-01' },
  feeds: ['first', 'second'].map(id => ({ id, name: id, source: 'local-file', provider: 'Test', importedAt: '2026-01-01', routeCount: 1, stopCount: 2, tripCount: 1, transferCandidates: 0, qualityScore: 100, requiredTables: {}, optionalTables: {}, warnings: [], routeMetrics: [], stopMetrics: [], routingStore: store })),
}
const config = { schemaVersion: 'vigo.config.v1', configured: true, setupRequired: false, storageRoot: '/fixture/cities', appearance: 'light', accent: 'graphite', basemap: 'none', offline: { localServer: true, storageWritable: true } }
let savedScenarios = { library: null, revision: 0 }
window.fetch = async (input, options = {}) => {
  const url = String(input)
  if (url === '/api/health') return Response.json({ ok: true, version: '1.0.0', config, offline: config.offline })
  if (url === '/api/config') return Response.json({ config })
  if (url === '/api/projects') return Response.json({ projects: [project] })
  if (url === '/api/projects/test-city') return Response.json({ project })
  if (url === '/api/projects/test-city/scenarios') {
    if (!options.method || options.method === 'GET') return Response.json(savedScenarios)
    const body = JSON.parse(options.body)
    savedScenarios = { revision: savedScenarios.revision + 1, library: { ...body.library, revision: savedScenarios.revision + 1 } }
    return Response.json(savedScenarios)
  }
  if (url === '/api/projects/test-city/reach') {
    requests.push(JSON.parse(options.body))
    // This fixture checks App request wiring; engine computation has its own real HTTP tests.
    return Response.json({ error: 'Request recorded' }, { status: 400 })
  }
  return Response.json({ error: 'Unused fixture endpoint: ' + url }, { status: 400 })
}
flushSync(() => createRoot(document.getElementById('root')).render(<App />))
const assert = (condition, message) => { if (!condition) throw Error(message) }
const until = async read => {
  const deadline = Date.now() + 5000
  while (Date.now() < deadline) { if (read()) return; await new Promise(resolve => setTimeout(resolve, 20)) }
  throw Error('Fixture timed out: ' + document.body.innerText)
}
function fill(element, value) {
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(element, String(value))
  flushSync(() => element.dispatchEvent(new Event('input', { bubbles: true })))
}
const fieldLabel = name => [...document.querySelectorAll('label.reach-setting-row')].find(label => label.querySelector('span')?.textContent === name)
function field(name) {
  const label = fieldLabel(name)
  if (!label) throw Error('Missing field: ' + name)
  return label.querySelector('input')
}
window.checkAnalysisRequest = async () => {
  await until(() => document.querySelector('.city-card-open'))
  flushSync(() => document.querySelector('.city-card-open').click())
  await until(() => document.querySelector('.sidebar-rail [aria-label="Analyze"]'))
  flushSync(() => document.querySelector('.sidebar-rail [aria-label="Analyze"]').click())
  await until(() => document.querySelector('.analysis-origin-toggle'))
  flushSync(() => document.querySelector('.analysis-origin-toggle').click())
  document.querySelector('.analysis-origin-coordinate-disclosure').open = true
  fill(document.querySelector('input[min="-90"]'), 42.360123456)
  fill(document.querySelector('input[min="-180"]'), -71.058987654)
  flushSync(() => document.querySelector('.analysis-origin-confirm').click())
  await until(() => !document.querySelector('.reach-run').disabled)
  document.querySelector('.reach-advanced').open = true
  const timeInput = document.querySelector('.reach-query-fields input[type=time]')
  const initialTime = timeInput.value
  fill(timeInput, '')
  assert(timeInput.value === initialTime, 'Clearing the clock must not replace Reach time with NaN')
  fill(field('Time budget'), 37.25); fill(field('Maximum transit rides'), 1)
  fill(field('Final walk limit'), 0.35); fill(field('Walking speed'), 4.65)
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 1 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(!document.querySelector('.reach-mode-tabs'), 'Retired Compare switch is still visible')
  const openView = name => flushSync(() => document.querySelector('.sidebar-rail [aria-label="' + name + '"]').click())
  openView('Scenarios')
  await until(() => document.querySelector('.scenario-network-settings'))
  const feedBox = () => [...document.querySelectorAll('.scenario-network-settings label')].find(label => label.textContent === 'first').querySelector('input')
  flushSync(() => feedBox().click())
  openView('Analyze')
  await until(() => !document.querySelector('.reach-run').disabled)
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 2 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(requests[1].feedIds.join() === 'second' && requests[1].baselineFeedIds.join() === 'first,second', 'Network remix lost its baseline or selected feeds')
  openView('Scenarios')
  await until(() => document.querySelector('.scenario-network-settings'))
  flushSync(() => feedBox().click())
  openView('Analyze')
  for (const request of requests) {
    assert(JSON.stringify(request.cutoffsMinutes) === '[10,20,30,37.25]', 'Reach must band below the exact budget')
  }
  for (const request of requests) {
    assert(request.maxTransfers === 0 && request.maxWalkKm === 0.35 && request.walkSpeedKph === 4.65, 'App lost precise travel limits')
    assert(request.origin.coordinate[0] === -71.058987654 && request.origin.coordinate[1] === 42.360123456, 'Origin precision was lost')
  }
  fill(field('Maximum transit rides'), '')
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 3 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(requests.slice(2).every(request => !('maxTransfers' in request)), 'Automatic ride limit was serialized as a number')
  // Arrive by: the chosen point becomes the destination and the clock its deadline.
  const timeChoice = label => flushSync(() => [...document.querySelectorAll('.reach-time-preference button')].find(button => button.textContent === label).click())
  const kicker = () => document.querySelector('.reach-origin-row .reach-section-kicker').textContent
  timeChoice('Arrive by')
  assert(kicker().startsWith('Destination'), 'Arrive by must name the point a destination')
  assert([...document.querySelectorAll('.reach-query-fields .reach-field > span')].some(span => span.textContent === 'Deadline'), 'Arrive by must label the clock a deadline')
  await until(() => !document.querySelector('.reach-run').disabled)
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 4 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(field('First walk limit').value === '0.35', 'Arrive by walks first, within the same limit')
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 5 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  for (const request of requests.slice(3)) {
    assert(request.timePreference === 'arrive' && !('origin' in request), 'Arrive by must send a destination, not an origin')
    assert(request.destination.coordinate[0] === -71.058987654 && request.destination.coordinate[1] === 42.360123456, 'Destination precision was lost')
    assert(request.departMinutes === requests[0].departMinutes, 'The deadline is the chosen clock')
  }
  timeChoice('Leave at')
  assert(kicker().startsWith('Origin'), 'Leave at restores the origin')
  fill(timeInput, '08:00')
  const simulation = [...document.querySelectorAll('label')].find(label => label.textContent === 'Simulate frequency schedules')
  simulation.closest('details').open = true
  flushSync(() => simulation.querySelector('input').click())
  fill(field('Departure window'), 90); fill(field('Simulated schedules'), 300)
  fill(field('Travel-time percentile'), 75); fill(field('Random seed'), 1234)
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 6 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(JSON.stringify(requests[5].monteCarlo) === JSON.stringify({ startMinutes: 480, endMinutes: 570, draws: 300, seed: 1234, percentiles: [75] }), 'App lost simulation controls')
  assert(requests[5].rasterSize === 96 && requests[5].includeStreetEdges === false, 'Simulation must use the bounded grid without per-draw edge output')
  timeChoice('Arrive by')
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === 7 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  assert(!requests[6].monteCarlo && requests[6].rasterSize > 96, 'Hidden simulation settings must not degrade ordinary arrival analysis')
  timeChoice('Leave at')
  const bikeButton = document.querySelector('.reach-travel-mode [aria-label="Bike"]')
  assert(bikeButton.textContent === 'Bike', 'Bicycle isochrones must have a visible mode label')
  flushSync(() => bikeButton.click())
  const preference = document.querySelector('select[aria-label="Bike preference"]')
  Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value').set.call(preference, 'quiet')
  flushSync(() => preference.dispatchEvent(new Event('change', { bubbles: true })))
  fill(document.querySelector('[aria-label="Cycling speed"]'), 21)
  for (const direction of ['Leave at', 'Arrive by']) {
    timeChoice(direction)
    const count = requests.length
    flushSync(() => document.querySelector('.reach-run').click())
    await until(() => requests.length === count + 1 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
    const request = requests.at(-1)
    assert(request.mode === 'bike' && request.bike.profile === 'quiet' && request.bike.speedKph === 21, 'Bicycle preferences must reach the native isochrone request')
    assert(request.rasterSize === 48 && request.surfaceSampling === 'cell-center' && !request.monteCarlo, 'Bike Reach must use its own grid and omit hidden transit simulation')
    assert(Boolean(request.destination) === (direction === 'Arrive by'), 'Bike isochrones must preserve their travel direction')
  }
  flushSync(() => document.querySelector('.reach-travel-mode [aria-label="Walk"]').click())
  assert(!fieldLabel('First walk limit') && !document.querySelector('[aria-label="Cycling speed"]'), 'Walking has no walk limit or bicycle settings')
  fill(field('Walking speed'), 5.2)
  timeChoice('Leave at')
  const walkCount = requests.length
  flushSync(() => document.querySelector('.reach-run').click())
  await until(() => requests.length === walkCount + 1 && !document.querySelector('.reach-run').textContent.includes('Cancel'))
  const walk = requests.at(-1)
  assert(walk.mode === 'walk' && walk.walkSpeedKph === 5.2 && !('maxWalkKm' in walk) && !walk.bike && !walk.monteCarlo, 'A walking Reach walks its whole budget at the chosen speed')
  assert(walk.rasterSize === 384 && walk.surfaceSampling === 'street', 'A walking Reach samples streets on the full grid')
  assert(walk.radiusKm >= Math.max(...walk.cutoffsMinutes) / 60 * 5.2, 'The walking square must hold the longest walk')
  return { networkRemix: true, exactLimits: true, walk: true, noHiddenWindow: true, automaticLimit: true, arriveBy: true, monteCarlo: true, bike: true, requests: requests.length }
}

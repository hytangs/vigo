import assert from 'node:assert/strict'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { createSsrTestServer as createServer } from './helpers/ssr-test-server.mjs'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import path from 'node:path'

const directory = await mkdtemp(path.join(tmpdir(), 'vigo-depart-now-ui-'))
const server = await createServer({ configFile: false, cacheDir: path.join(directory, 'vite-cache'), server: { host: '127.0.0.1', port: 0 } })
try {
  const { SidebarPathfinderBox, RoutingDetailPanel } = await server.ssrLoadModule('/src/components/PathfinderPanel.tsx')
  const props = {
    routingEnabled: false, routingOrigin: null, routingWaypoints: [], routingDestination: null,
    routingPlan: null, routingChoices: [], routingScopeStatus: 'ready', routingStoreReady: true,
    routingTimePreference: 'arrive', routingMode: 'transit', routingDataMode: 'realtime',
    routingDepartureWindowMinutes: 20, routingMaxWalkKm: 1.2, routingAllowLongWalk: false, routingAllowStreetTransfers: true, routingMinimumTransferBufferMinutes: 0,
    routingActivity: { kind: 'idle', title: '', detail: '' }, routingAlternativesLoading: false,
    routingServiceDate: '2026-09-15', routingServiceCoverage: null,
    routingServiceDateAvailability: 'outside', routingServiceDateOptions: [{ date: '2026-09-16', label: 'September 16' }],
    storeBackedRouting: true, scheduleTimeMinutes: 480, routingPickIndex: null,
  }
  const render = patch => renderToStaticMarkup(createElement(SidebarPathfinderBox, { ...props, ...patch }))
  const live = render()
  assert.match(live, /aria-pressed="true"[^>]*>Now<\/button>/)
  assert.doesNotMatch(live, /type="(?:date|time)"|aria-pressed="true"[^>]*>Arrive by|September 16|Date outside timetable/,
    'Realtime exposes no stale clock, arrive-by, or historical date correction')
  assert.match(live, /Departure search window/, 'Retained arrive-by does not hide the live departure search control')
  assert.match(live, /Allow walks between stations or stops/)
  assert.match(live, /Minimum transfer buffer/)
  assert.match(live, /value="0" selected=""/)
  assert.match(render({ routingMinimumTransferBufferMinutes: 5 }), /5 min buffer/)
  const viaBuffer = render({ routingMinimumTransferBufferMinutes: 5, routingWaypoints: [{ coordinate: [0, 0], label: 'Via', source: 'map' }] })
  assert.match(viaBuffer, /Transfer limits are available for routes without via points/)
  assert.doesNotMatch(viaBuffer, /5 min buffer/)
  assert.match(live, /id="pathfinder-street-transfers"[^>]*checked=""/)
  const stationOnly = render({ routingAllowStreetTransfers: false })
  assert.doesNotMatch(stationOnly, /id="pathfinder-street-transfers"[^>]*checked=""/)
  assert.match(stationOnly, /No street transfers/)

  const research = render({ routingDataMode: 'scheduled', routingServiceDateAvailability: 'covered' })
  assert.doesNotMatch(research, /aria-pressed="true"[^>]*>Now</)
  assert.match(research, /aria-label="Routing service date"[^>]*value="2026-09-15"/)
  assert.match(research, /aria-label="Routing time"[^>]*value="08:00"/)
  assert.match(research, /aria-pressed="true"[^>]*>Arrive by<\/button>/, 'Research retains the original arrive-by selection')
  const capped = render({ routingMaxTransfers: 1 })
  assert.match(capped, /option value="1" selected=""/, 'Two-point routes retain the requested transfer limit')
  const via = render({ routingMaxTransfers: 1, routingWaypoints: [{ id: 'via', label: 'Via', lat: 0, lon: 0, source: 'map' }] })
  assert.match(via, /id="pathfinder-max-transfers"[^>]*disabled=""/, 'Via-point routes cannot select the unsupported transfer cap')
  assert.match(via, /option value="" selected=""/, 'Disabled control shows the effective unlimited search')
  assert.match(via, /Transfer limits are available for routes without via points/)
  assert.doesNotMatch(via, /≤1 transfers/, 'The summary cannot claim a cap that was not applied')
  const unavailable = render({ routingPlan: { status: 'blocked', title: 'No timetable service', detail: 'No complete timetable for this service date.' } })
  assert.match(unavailable, /Timetable unavailable for now/)
  assert.match(unavailable, /Use Scheduled/)
  assert.doesNotMatch(unavailable, /September 16|type="date"/, 'A missing current timetable cannot silently redirect realtime to historical service')
  for (const routingMode of ['walk', 'drive']) {
    const street = render({ routingMode })
    assert.doesNotMatch(street, /Depart now/)
    assert.match(street, /aria-label="Routing time"[^>]*value="08:00"/, 'Street mode retains its clock')
    assert.doesNotMatch(street, /Allow walks between stations or stops/)
  }
  const detailPlan = {
    status: 'ready', travelMode: 'transit', timePreference: 'depart',
    departMinutes: 480, arriveMinutes: 510, durationMinutes: 30, walkMinutes: 5,
    rideMinutes: 20, waitMinutes: 5, transfers: 0, maxWalkKm: 1.2,
    origin: { label: 'Origin' }, destination: { label: 'Destination' },
    diagnostics: { departurePresentation: { requestedDepartMinutes: 460 } },
    legs: [
      { type: 'walk', fromName: 'Origin', toName: 'Station', startMinutes: 480, endMinutes: 485,
        durationMinutes: 5, distanceKm: .3, stationAccessStatus: 'unverified' },
      { type: 'ride', fromName: 'Station', toName: 'Destination', startMinutes: 490, endMinutes: 510,
        durationMinutes: 20, distanceKm: 4, stopCount: 5, routeShortName: 'Orange Line', routeColor: 'ED8B00', geometrySource: 'shape' },
    ],
  }
  const unchanged = structuredClone(detailPlan)
  const details = renderToStaticMarkup(createElement(RoutingDetailPanel, { plan: detailPlan, onClose() {} }))
  assert.match(details, /<h2>30<small>min total<\/small><\/h2>/)
  assert.match(details, /Leave 20m after your requested time/)
  assert.match(details, /5m waiting en route/)
  assert.match(details, /5m wait at Station/)
  assert.match(details, /Orange Line/)
  assert.doesNotMatch(details, /Station entrance \/ platform path unverified/)
  assert.match(details, /Arrive at Destination/)
  assert.doesNotMatch(details, /Why this journey is shown|sidebox-itinerary-summary|label="Ready"/)
  assert.deepEqual(detailPlan, unchanged, 'Itinerary presentation never mutates routing results')
  // Current results name GTFS shapes 'gtfs_shape'; saved results may say 'shape'.
  const currentVocabulary = renderToStaticMarkup(createElement(RoutingDetailPanel, { plan: { ...detailPlan,
    legs: [detailPlan.legs[0], { ...detailPlan.legs[1], geometrySource: 'gtfs_shape' }] }, onClose() {} }))
  assert.equal(currentVocabulary, details)
  assert.doesNotMatch(currentVocabulary, /map line inferred from stops/)

  const simple = { ...detailPlan, id: 'simple', departMinutes: 480, arriveMinutes: 530,
    durationMinutes: 50, transfers: 1, walkMinutes: 25, recommended: true, choiceLabel: 'Earliest arrival',
    diagnostics: { departureWindow: { centerMinutes: 480 } },
    legs: [{ ...detailPlan.legs[1], routeShortName: 'SIMPLE' }] }
  const chain = { ...simple, id: 'chain', departMinutes: 485, durationMinutes: 45,
    transfers: 4, walkMinutes: 12, recommended: false, choiceLabel: 'Shortest journey',
    legs: [{ ...detailPlan.legs[1], routeShortName: 'CHAIN' }] }
  const ranked = render({ routingPlan: simple, routingChoices: [chain, simple], routingTimePreference: 'depart' })
  assert(ranked.indexOf('CHAIN') < ranked.indexOf('SIMPLE'),
    'Equal arrivals prefer the shorter journey before transfers and walking.')
  assert.equal((ranked.match(/>50<small>min<\/small><\/b>/g) ?? []).length, 1)
  assert.equal((ranked.match(/>45<small>min<\/small><\/b>/g) ?? []).length, 1,
    'Each card duration matches its own leave and arrival clocks.')
  assert.match(ranked, /Leave 5m after your requested time/)
  const sameTransfers = render({ routingPlan: simple, routingChoices: [{ ...chain, transfers: 1, walkMinutes: 30 }, simple] })
  assert(sameTransfers.indexOf('CHAIN') < sameTransfers.indexOf('SIMPLE'),
    'Shorter journey breaks an arrival tie even with more walking.')
  const screenshotChoices = [
    ['EARLIEST', 484, 522, 26, 0],
    ['BUS69', 481, 526, 16, 1],
    ['BUS85', 484, 526, 21, 1],
    ['BUS91', 494, 535, 15, 1],
    ['BUS83', 496, 535, 16, 1],
  ].map(([id, departMinutes, arriveMinutes, walkMinutes, transfers]) => ({
    ...simple, id, departMinutes, arriveMinutes, walkMinutes, transfers,
    durationMinutes: arriveMinutes - departMinutes,
    legs: [{ ...simple.legs[0], routeShortName: id, geometrySource: undefined }],
  }))
  const screenshotRanking = render({ routingPlan: screenshotChoices[0], routingChoices: screenshotChoices })
  const expected = ['EARLIEST', 'BUS85', 'BUS69', 'BUS83', 'BUS91']
  for (let i = 1; i < expected.length; i++) {
    assert(screenshotRanking.indexOf(expected[i - 1]) < screenshotRanking.indexOf(expected[i]),
      'Earlier arrival stays first; 42 beats 45 at 08:46, and 39 beats 41 at 08:55.')
  }
  const arriveCards = render({ routingPlan: { ...simple, timePreference: 'arrive' } })
  assert.match(arriveCards, /title="Time from leaving to arriving"/)
  assert.doesNotMatch(arriveCards, /from the requested departure/)

  const connection = { ...detailPlan, legs: [
    { ...detailPlan.legs[1], tripId: 'first-trip', startMinutes: 480, endMinutes: 490 },
    { ...detailPlan.legs[1], tripId: 'next-trip', startMinutes: 490, endMinutes: 510 },
  ] }
  const renderConnection = plan => renderToStaticMarkup(createElement(RoutingDetailPanel, { plan, onClose() {} }))
  assert.match(renderConnection(connection), /No time between vehicles/,
    'A zero-margin change of vehicle is visible in the itinerary.')
  assert.doesNotMatch(renderConnection({ ...connection, legs: [connection.legs[0], { ...connection.legs[1], startMinutes: 491 }] }), /No time between vehicles/)
  assert.doesNotMatch(renderConnection({ ...connection, legs: [connection.legs[0], { ...connection.legs[1], tripId: 'first-trip' }] }), /No time between vehicles/,
    'Remaining on the same trip is not presented as a vehicle change.')
  const central = { ...detailPlan, departMinutes: 484, arriveMinutes: 522, durationMinutes: 38,
    walkMinutes: 28, rideMinutes: 6, waitMinutes: 4, transfers: 1,
    diagnostics: { departurePresentation: { requestedDepartMinutes: 480 } },
    legs: [
      { ...detailPlan.legs[0], startMinutes: 484, endMinutes: 488, durationMinutes: 4, toName: 'Kendall/MIT' },
      { ...detailPlan.legs[1], tripId: 'first', startMinutes: 488, endMinutes: 490, durationMinutes: 2, fromName: 'Kendall/MIT', toName: 'Central' },
      { ...detailPlan.legs[1], tripId: 'second', startMinutes: 494, endMinutes: 498, durationMinutes: 4, fromName: 'Central', toName: 'Harvard' },
      { ...detailPlan.legs[0], startMinutes: 498, endMinutes: 522, durationMinutes: 24, fromName: 'Harvard', toName: 'Destination' },
    ] }
  const centralDetails = renderConnection(central)
  assert.match(centralDetails, /<h2>38<small>min total<\/small><\/h2>/)
  assert.match(centralDetails, /Leave 4m after your requested time/)
  assert.match(centralDetails, /<time class="journey-clock"><span class="visually-hidden">Arrive <\/span>08:10<\/time>/)
  assert.match(centralDetails, /4m wait at Central · depart 08:14/)
  const centralCard = render({ routingPlan: { ...central, id: 'central' }, routingTimePreference: 'depart' })
  assert.match(centralCard, />38<small>min<\/small>/)
  assert.match(centralCard, /title="Waiting en route"><b>4m<\/b>/)
  assert.doesNotMatch(centralCard, />8m<\/b><small>wait/)
  console.log('Depart now presentation passed: fixed realtime clock, retained research date/time and arrive-by, current-date failure, and unchanged street controls.')
} finally { await server.close(); await rm(directory, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 }) }

import assert from 'node:assert/strict'
import { createElement } from 'react'
import { renderToStaticMarkup } from 'react-dom/server'
import { importTestModules } from './helpers/import-test-modules.mjs'

const [presentation, analysis, { NetworkTimetable }, { openRouteAnalysis }, { createScheduleCollection }] = await importTestModules('app/gtfsPresentation.ts', 'app/gtfsAnalysis.ts', 'components/NetworkTimetable.tsx', 'app/scheduledTrips.ts', 'app/networkScheduleCollection.ts')
const stops = [
  { id: 'a', name: 'Harvard', platformCode: '1' },
  { id: 'b', name: 'Central' },
  { id: 'c', name: 'Branch terminus' },
]
const route = {
  id: 'outbound', routeId: '1', directionId: '0', patternRank: 1,
  shortName: '1', longName: 'Harvard–Central', color: '#d59100',
  tripCount: 200, headwayMinutes: 15, spanHours: 23, serviceHours: 90,
  stopCount: 2, stopIds: ['a', 'b'], coordinates: [[-71.12, 42.37], [-71.1, 42.36]], points: [],
  status: 'baseline', geometrySource: 'shape', shapeId: 'shape-1',
  analysisSource: 'focused', analysisServiceDate: '2026-09-12', serviceVariantCount: 1,
  firstDepartureMinutes: 60, lastArrivalMinutes: 1440,
  scheduledTrips: [
    { tripId: 'late-1', firstDepartureMinutes: 1430, lastArrivalMinutes: 1460 },
    { tripId: 'late-2', firstDepartureMinutes: 1450, lastArrivalMinutes: 1480 },
  ],
}
const loop = {
  ...route, id: 'loop', directionId: undefined, patternRank: 2,
  stopIds: ['a', 'b', 'a'], geometrySource: 'stop_sequence', scheduledTrips: [],
}
assert.equal(presentation.gtfsDirectionLabel(undefined), 'Direction not provided')
assert.equal(presentation.gtfsDirectionLabel(''), 'Direction not provided')
assert.equal(presentation.gtfsDirectionLabel('0'), 'Direction 0')
assert.deepEqual(presentation.orderedGtfsPatterns([loop, route]).map((item) => item.id), ['outbound', 'loop'])
assert.deepEqual(presentation.gtfsPatternStops(loop, stops).map((stop) => [stop.order, stop.name]), [
  [1, 'Harvard'], [2, 'Central'], [3, 'Harvard'],
], 'Loop stop revisits must remain separate ordered occurrences.')
assert.equal(presentation.gtfsPatternStops({ ...route, stopIds: ['unknown'] }, stops)[0].name, 'unknown')
assert.equal(presentation.gtfsServiceClock(1440), '24:00')
assert.equal(presentation.gtfsServiceClock(1800), '30:00')
assert.equal(presentation.gtfsPatternTimetable(route).tripCount, 2, 'A selected service date must not display the feed-wide trip total as daily trips.')
assert.equal(presentation.gtfsPatternTimetable(route).spanLabel, '23:50–24:40')
assert.deepEqual(presentation.gtfsPatternTimetable(loop), {
  dated: true, tripCount: 0, frequencyBased: false, startMinutes: undefined, endMinutes: undefined, spanLabel: 'No trips on this date',
}, 'An inactive branch must not retain a misleading all-calendar service band.')
assert.equal(presentation.gtfsPatternTimetable({ ...route, analysisServiceDate: undefined }).tripCount, 200)
assert.equal(presentation.gtfsPatternTimetable({ ...route, scheduledTrips: undefined, firstDepartureMinutes: undefined, lastArrivalMinutes: undefined }).spanLabel, 'Times unavailable')

const scopedRoute = { ...route, id: 'feed-a::outbound' }
assert.equal(analysis.routeHasCompleteGtfsAnalysis(scopedRoute, {
  routes: [scopedRoute, { ...route, id: 'feed-b::outbound' }],
}), true, 'A route_id reused by another feed must not trigger endless focused-analysis refetches.')
assert.equal(analysis.routeHasCompleteGtfsAnalysis({ ...scopedRoute, spanHours: 0, firstDepartureMinutes: 0, lastArrivalMinutes: 0, scheduledTrips: [] }, {
  routes: [scopedRoute],
}), true, 'An explicit focused zero-span analysis is complete.')
const merged = analysis.mergeGtfsRouteAnalysis({ feeds: [{
  id: 'feed-a', routeMetrics: [route, { ...route, id: 'stale-branch' }], stopMetrics: [],
  mapPreview: { routes: [route, { ...route, id: 'stale-branch' }], stops: [], stopPairs: [
    { id: 'old-pair', patternId: 'stale-branch' },
    { id: 'unrelated-pair', patternId: 'other-route' },
  ] },
}] }, 'feed-a', { routes: [route], stops: [], stopPairs: [{ id: 'new-pair', patternId: route.id }] })
assert.deepEqual(merged.feeds[0].mapPreview.stopPairs.map((pair) => pair.id), ['unrelated-pair', 'new-pair'], 'Replacing focused branches must also remove stop pairs belonging to retired patterns.')

{
  // A line that publishes no stop times has been answered; asking again would never end.
  const shell = (id) => ({ id, routeId: id, stopIds: [], tripCount: 2, serviceVariantCount: 1 })
  const project = { feeds: [{ id: 'feed-a', routeMetrics: [shell('S1'), shell('S2'), shell('R')], stopMetrics: [], mapPreview: { routes: [shell('S1'), shell('S2'), shell('R')], stops: [], stopPairs: [] } }] }
  const collection = createScheduleCollection()
  for (const id of ['S1', 'S2']) collection.add({ feedId: 'feed-a', analysis: openRouteAnalysis({ memberRouteIds: [id], lines: {}, routes: [], stops: [], stopPairs: [] }, '2026-12-24') })
  const [{ analysis: day }] = collection.finish()
  const { routes } = analysis.mergeGtfsRouteAnalysis(project, 'feed-a', day).feeds[0].mapPreview
  const complete = (date) => routes.map((entry) => analysis.routeHasCompleteGtfsAnalysis(entry, { routes }, date))
  assert.deepEqual(complete('2026-12-24'), [true, true, false], 'Only the lines that were read are finished')
  assert.deepEqual(complete('2026-12-25'), [false, false, false], 'Another date is still read')
  assert.equal(presentation.gtfsPatternTimetable(routes[0]).tripCount, 0)
}

const render = (mode) => renderToStaticMarkup(createElement(NetworkTimetable, {
  serviceDate: '2026-09-14', onServiceDateChange: () => {},
  feed: { name: 'Fixture GTFS' }, preview: { routes: [loop, route], stops }, selectedRoute: loop,
  analysisLoading: false, analysisError: '', routeRenderMode: mode,
  onRouteRenderModeChange() {}, onSelectPattern() {}, onSelectStop() {}, onOpenSources() {}, onClearSelection() {},
}))
const patternHtml = render('pattern')
assert.match(patternHtml, /Show P1, Direction 0, from Harvard to Central, 2 stops/)
assert.match(patternHtml, /Show P2, Direction not provided, from Harvard to Harvard, 3 stops/)
assert.match(patternHtml, /Stops · Direction not provided/)
assert.equal((patternHtml.match(/class="network-stop-button"/g) || []).length, 3, 'Each loop stop remains a separate arrival-board link')
assert.match(patternHtml, /<details class="[^"]*\bobject-disclosure\b[^"]*"><summary><svg[^]*?Route variants/, 'Variants are secondary controls')
assert.match(patternHtml, /shape_id=shape-1/)
assert.match(patternHtml, /No trips on this date/)
assert.match(patternHtml, /23:50–24:40/, 'Overnight service keeps its extended-hour clocks')
assert.match(patternHtml, /Stop connections · exact path unavailable/)
assert.doesNotMatch(patternHtml, /Primary/)
assert.match(render('service'), /<button[^>]+aria-label="Direction 0, select main pattern, 2 scheduled trips, 23:50–24:40"/)
console.log('GTFS inspector checks passed: branch identities, ordered loops, dated bands, overnight clocks, focused-analysis scope, and rendered controls.')

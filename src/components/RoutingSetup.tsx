import { BikeRoutingSettings } from './BikeRoutingSettings'
import { ScenarioNetworkPicker } from './scenarios/ScenarioNetworkPicker'
import { Accessibility, ChevronDown, Clock3, SlidersHorizontal } from 'lucide-react'
import { useEffect, useId, useRef, useState, type CSSProperties, type KeyboardEvent } from 'react'
import { classNames } from '../domain'
import { canExpandWalking, routingTimeOptions } from '../app/uiOptions'
import { publicRouting } from '../app/publicRouting'
import { formatScheduleClock } from '../scheduledVehicles'
import type { SidebarPathfinderBoxProps } from './PathfinderPanel'

type RoutingSetupProps = Pick<SidebarPathfinderBoxProps,
  'routingMode' | 'routingBike' | 'onRoutingBikeChange' | 'routingNetwork' | 'routingDataMode' | 'routingTimePreference' | 'routingServiceDate'
  | 'routingServiceCoverage' | 'routingServiceDateAvailability' | 'scheduleTimeMinutes' | 'routingWaypoints'
  | 'routingWheelchair' | 'routingWheelchairAvailable' | 'onRoutingWheelchairChange'
  | 'routingWheelchairReason' | 'routingWheelchairPreparing' | 'onPrepareWheelchair'
  | 'routingDepartureWindowMinutes' | 'routingMaxTransfers' | 'routingMinimumTransferBufferMinutes'
  | 'routingMaxWalkKm' | 'routingAllowStreetTransfers' | 'routingAllowMoreWalking' | 'routingAllowLongWalk'
  | 'onRoutingDataModeChange' | 'onRoutingTimePreferenceChange' | 'onRoutingServiceDateChange'
  | 'onScheduleTimeChange' | 'onRoutingDepartureWindowChange' | 'onRoutingMaxTransfersChange'
  | 'onRoutingMinimumTransferBufferChange' | 'onRoutingMaxWalkKmChange'
  | 'onRoutingAllowStreetTransfersChange' | 'onRoutingAllowMoreWalkingChange' | 'onRoutingAllowLongWalkChange'> & {
  /** Fold to the summary when journeys first arrive, so results take the panel. */
  resultsShown?: boolean
}

/** One settings surface. Tabs only change presentation; routing state stays with the caller. */
export function RoutingSetup(props: RoutingSetupProps) {
  const {
    routingWheelchair = false, routingWheelchairAvailable = false, onRoutingWheelchairChange,
    routingWheelchairReason, routingWheelchairPreparing, onPrepareWheelchair,
    routingMode, routingBike = {profile:'balanced',speedKph:18}, onRoutingBikeChange, routingNetwork, routingDataMode, routingTimePreference, routingServiceDate,
    routingServiceCoverage, routingServiceDateAvailability, scheduleTimeMinutes, routingWaypoints,
    routingDepartureWindowMinutes, routingMaxTransfers, routingMinimumTransferBufferMinutes,
    routingMaxWalkKm, routingAllowStreetTransfers, routingAllowMoreWalking, routingAllowLongWalk,
    onRoutingDataModeChange, onRoutingTimePreferenceChange, onRoutingServiceDateChange,
    onScheduleTimeChange, onRoutingDepartureWindowChange, onRoutingMaxTransfersChange,
    onRoutingMinimumTransferBufferChange, onRoutingMaxWalkKmChange,
    onRoutingAllowStreetTransfersChange, onRoutingAllowMoreWalkingChange, onRoutingAllowLongWalkChange, resultsShown = false,
  } = props
  const id = useId()
  const [tab, setTab] = useState<'when' | 'preferences'>('when')
  const [collapsed, setCollapsed] = useState(publicRouting)
  const resultsWereShown = useRef(resultsShown)
  useEffect(() => {
    if (resultsShown && !resultsWereShown.current) setCollapsed(true)
    resultsWereShown.current = resultsShown
  }, [resultsShown])
  const transit = routingMode === 'transit'
  const bike = routingMode === 'bike'
  const showDate = transit || (bike && !publicRouting)
  const activeTab = transit ? tab : 'when'
  const departNow = transit && routingDataMode === 'realtime'
  const realtimeAvailable = !routingNetwork?.selectedId
  const realtimeUnavailableReason = routingNetwork?.selectedId ? 'Scenarios run on the published timetable.' : undefined
  // Wheelchair networks are prepared from the published timetable; live service carries no accessibility data.
  const wheelchairReason = !routingWheelchairAvailable ? routingWheelchairReason || 'Prepare wheelchair routing for this City'
    : departNow ? 'Wheelchair routing uses the published timetable' : ''
  const transferLimitUnavailable = routingWaypoints.length > 0
  const maxTransfers = transferLimitUnavailable ? undefined : routingMaxTransfers
  const buffer = transferLimitUnavailable ? 0 : routingMinimumTransferBufferMinutes
  const canExpand = canExpandWalking(routingMaxWalkKm, routingWheelchair, routingWaypoints.length)
  const maximumWalkKm = publicRouting ? 2.4 : 5
  const scenario = routingNetwork?.scenarios.find(item => item.id === routingNetwork.selectedId)
  const searchSummary = departNow || routingTimePreference === 'depart'
    ? routingDepartureWindowMinutes ? 'Later departures' : 'Exact time'
    : routingDepartureWindowMinutes ? 'Earlier arrivals' : 'Arrive by'
  const summary = [scenario?.name ?? '', routingWheelchair ? 'Wheelchair' : '', searchSummary, `${routingMaxWalkKm.toFixed(1)} km access`,
    canExpand && routingAllowMoreWalking ? 'More walking up to 2.4 km' : '',
    maxTransfers === undefined ? '' : `≤${maxTransfers} transfers`,
    routingAllowStreetTransfers === false ? 'No street transfers' : '', buffer > 0 ? `${buffer} min buffer` : ''].filter(Boolean).join(' · ')
  const whenSummary = departNow ? 'Depart now'
    : `${showDate && routingTimePreference === 'arrive' ? 'Arrive by' : 'Depart at'} ${formatScheduleClock(scheduleTimeMinutes)}${showDate ? ` · ${routingServiceDate}` : ''}`

  function changeTime(value: string) {
    const match = /^(\d{1,2}):(\d{2})$/.exec(value)
    if (!match) return
    onScheduleTimeChange(Math.max(0, Math.min(1435, Number(match[1]) * 60 + Number(match[2]))))
  }
  function moveTab(event: KeyboardEvent<HTMLButtonElement>) {
    if (!['ArrowLeft', 'ArrowRight', 'Home', 'End'].includes(event.key)) return
    event.preventDefault()
    const next = event.key === 'Home' ? 'when' : event.key === 'End' ? 'preferences' : activeTab === 'when' ? 'preferences' : 'when'
    setTab(next)
    document.getElementById(`${id}-${next}-tab`)?.focus()
  }

  return <section className="routing-setup" aria-label="Journey settings">
    <header className="routing-setup-header">
    <span className="routing-setup-title">{publicRouting ? whenSummary : <><SlidersHorizontal size={14} aria-hidden="true" />Journey settings</>}</span>
      {!publicRouting && onRoutingWheelchairChange ? <button type="button" className="kit-icon-button routing-wheelchair" aria-pressed={routingWheelchair}
        disabled={routingWheelchairPreparing || (Boolean(wheelchairReason) && !onPrepareWheelchair)}
        aria-label={routingWheelchairPreparing ? 'Preparing wheelchair routing' : !routingWheelchairAvailable && onPrepareWheelchair ? 'Prepare wheelchair routing' : 'Wheelchair routing'}
        title={!routingWheelchairAvailable && onPrepareWheelchair ? 'Prepare accessible streets and transit from this City’s source files' : wheelchairReason || 'Wheelchair routing'}
        onClick={() => !routingWheelchairAvailable && onPrepareWheelchair ? onPrepareWheelchair() : onRoutingWheelchairChange(!routingWheelchair)}><Accessibility size={15} aria-hidden="true" /></button> : null}
      <button type="button" className="routing-setup-fold" aria-expanded={!collapsed} aria-controls={`${id}-content`}
        aria-label={collapsed ? 'Expand journey settings' : 'Collapse journey settings'}
        title={collapsed ? 'Expand journey settings' : 'Collapse journey settings'} onClick={() => setCollapsed(value => !value)}>
        <ChevronDown size={15} aria-hidden="true" />
      </button>
    </header>

    <div id={`${id}-content`} hidden={collapsed}>
    {transit && routingNetwork?.scenarios.length ? <ScenarioNetworkPicker label="Network" ariaLabel="Route network" value={routingNetwork.selectedId}
      baselineLabel={routingNetwork.baselineLabel ?? 'City timetable'} options={routingNetwork.scenarios} onChange={routingNetwork.onChange} /> : null}
    {transit && routingNetwork?.error ? <p className="routing-setup-note is-error" role="alert">{routingNetwork.error}</p> : null}
    {transit ? <div className="routing-setup-tabs" role="tablist" aria-label="Journey settings">
      {(['when', 'preferences'] as const).map(value => <button key={value} type="button" role="tab"
        id={`${id}-${value}-tab`} aria-controls={`${id}-${value}-panel`} aria-selected={activeTab === value}
        tabIndex={activeTab === value ? 0 : -1} onKeyDown={moveTab} onClick={() => setTab(value)}>
        {value === 'when' ? <Clock3 size={13} aria-hidden="true" /> : <SlidersHorizontal size={13} aria-hidden="true" />}
        {value === 'when' ? 'When' : 'Preferences'}
      </button>)}
    </div> : null}

    <div className="routing-setup-panel" id={`${id}-when-panel`} role={transit ? 'tabpanel' : undefined}
      aria-labelledby={transit ? `${id}-when-tab` : undefined} hidden={activeTab !== 'when'}
      onInvalid={event => {
        if (!collapsed && activeTab === 'when') return
        // Native date validation must reveal the field before trying to focus it.
        event.preventDefault()
        const input = event.target as HTMLInputElement
        setCollapsed(false)
        setTab('when')
        requestAnimationFrame(() => input.reportValidity())
      }}>
      {showDate ? <div className="studio-tabs routing-setup-time" role="group" aria-label="Departure time" aria-describedby={transit ? "pathfinder-data-mode-help" : undefined}>
        {transit ? <button type="button" aria-pressed={departNow} disabled={!realtimeAvailable} title={realtimeUnavailableReason}
          onClick={() => { if (routingWheelchair) onRoutingWheelchairChange?.(false); onRoutingTimePreferenceChange('depart'); onRoutingDataModeChange('realtime') }}>Now</button> : null}
        {routingTimeOptions.map(option => <button key={option.value} type="button" aria-pressed={!departNow && routingTimePreference === option.value}
          onClick={() => { onRoutingTimePreferenceChange(option.value); if (departNow) onRoutingDataModeChange('scheduled') }}>{option.value === 'arrive' ? 'Arrive by' : 'Depart at'}</button>)}
      </div> : <span className="routing-setup-label">Depart at</span>}
      {!departNow ? <div className="routing-setup-datetime">
        {showDate ? <label className={classNames('routing-setup-input', transit && routingServiceDateAvailability === 'outside' && 'is-outside')}>
          <span>Date</span><input type="date" value={routingServiceDate} min={transit ? routingServiceCoverage?.completeStartDate : undefined} max={transit ? routingServiceCoverage?.completeEndDate : undefined} onChange={event => onRoutingServiceDateChange(event.currentTarget.value)} aria-label="Routing service date" />
        </label> : null}
        <label className="routing-setup-input"><span>Time</span><input type="time" value={formatScheduleClock(scheduleTimeMinutes)} onChange={event => changeTime(event.currentTarget.value)} aria-label="Routing time" /></label>
      </div> : null}
      {bike ? <BikeRoutingSettings value={routingBike} onChange={onRoutingBikeChange} arrive={showDate && routingTimePreference === 'arrive'} /> : null}
      {transit ? <p className="routing-setup-note" id="pathfinder-data-mode-help">{departNow ? publicRouting ? 'Departs now using the published timetable.' : 'Departs when you run the route, with live updates where available.' : 'Published timetable for this date and time.'}</p> : null}
    </div>

    {transit ? <div className="routing-setup-panel" id={`${id}-preferences-panel`} role="tabpanel" aria-labelledby={`${id}-preferences-tab`} hidden={activeTab !== 'preferences'}>
      {departNow || routingTimePreference === 'depart' ? <div className="routing-preference-section">
        <span className="routing-setup-label">Departure search</span>
        <div className="studio-tabs routing-setup-source" role="group" aria-label="Departure search window">
          <button type="button" onClick={() => onRoutingDepartureWindowChange(0)} aria-pressed={routingDepartureWindowMinutes === 0}>Exact time</button>
          <button type="button" onClick={() => onRoutingDepartureWindowChange(20)} aria-pressed={routingDepartureWindowMinutes === 20}>Later departures</button>
        </div>
      </div> : <div className="routing-preference-section">
        <span className="routing-setup-label">Arrival search</span>
        <div className="studio-tabs routing-setup-source" role="group" aria-label="Arrival search window">
          <button type="button" onClick={() => onRoutingDepartureWindowChange(0)} aria-pressed={routingDepartureWindowMinutes === 0}>Exact time</button>
          <button type="button" onClick={() => onRoutingDepartureWindowChange(20)} aria-pressed={routingDepartureWindowMinutes === 20}>Earlier arrivals</button>
        </div>
      </div>}
      <div className="routing-preference-section">
        <div className="routing-setup-columns">
          <label className="routing-setup-select" htmlFor="pathfinder-max-transfers"><span>Maximum transfers</span>
            <select id="pathfinder-max-transfers" value={maxTransfers ?? ''} disabled={transferLimitUnavailable} aria-describedby={transferLimitUnavailable ? 'pathfinder-transfer-limit-note' : undefined} onChange={event => onRoutingMaxTransfersChange(event.currentTarget.value === '' ? undefined : Number(event.currentTarget.value))}>
              <option value="">Unlimited</option>{Array.from({ length: publicRouting ? 9 : 32 }, (_, count) => <option key={count} value={count}>{count === 0 ? 'Direct only' : count}</option>)}
            </select>
          </label>
          <label className="routing-setup-select" htmlFor="pathfinder-transfer-buffer"><span>Transfer buffer</span>
            <select id="pathfinder-transfer-buffer" value={buffer} disabled={transferLimitUnavailable} aria-label="Minimum transfer buffer" onChange={event => onRoutingMinimumTransferBufferChange(Number(event.currentTarget.value))}>
              {[0, 1, 2, 3, 5, 10, 15, 20, 30, 60].filter(minutes => !publicRouting || minutes <= 15).map(minutes => <option key={minutes} value={minutes}>{minutes === 0 ? 'None' : `${minutes} min`}</option>)}
            </select>
          </label>
        </div>
        {transferLimitUnavailable ? <p className="routing-setup-note" id="pathfinder-transfer-limit-note">Transfer limits are available for routes without via points.</p> : null}
        <label className="routing-setup-toggle"><span><strong>Walk between stops</strong><small>Connect nearby stations and stops</small></span>
          <input id="pathfinder-street-transfers" type="checkbox" role="switch" aria-label="Allow walks between stations or stops" checked={routingAllowStreetTransfers} onChange={event => onRoutingAllowStreetTransfersChange(event.currentTarget.checked)} />
        </label>
      </div>
      <div className="routing-preference-section">
        <label className="routing-setup-range-label" htmlFor="pathfinder-walk-range"><span>Walk to / from transit</span><strong>{routingMaxWalkKm.toFixed(1)} <small>km</small></strong></label>
        <input className="routing-setup-range" id="pathfinder-walk-range" type="range" min={0.2} max={maximumWalkKm} step={0.1} value={routingMaxWalkKm}
          style={{ '--range-progress': `${(routingMaxWalkKm - .2) / (maximumWalkKm - .2) * 100}%` } as CSSProperties}
          aria-valuetext={`${routingMaxWalkKm.toFixed(1)} kilometers`} onChange={event => onRoutingMaxWalkKmChange(Number(event.currentTarget.value))} />
        <div className="routing-setup-range-scale" aria-hidden="true"><span>0.2 km</span><span>{maximumWalkKm} km</span></div>
        {canExpand ? <label className="routing-setup-toggle"><span><strong>More walking</strong><small id="pathfinder-more-walk-help">Allow faster transit options with up to 2.4 km at each end</small></span>
          <input id="pathfinder-more-walk" type="checkbox" role="switch" aria-label="More walking" aria-describedby="pathfinder-more-walk-help"
            checked={routingAllowMoreWalking} onChange={event => onRoutingAllowMoreWalkingChange(event.currentTarget.checked)} />
        </label> : null}
        {publicRouting ? null : <label className="routing-setup-toggle"><span><strong>Longer walk-only trips</strong><small>Compare a direct walk beyond the limit</small></span>
          <input id="pathfinder-long-walk" type="checkbox" role="switch" aria-label="Allow longer end-to-end walks" checked={routingAllowLongWalk} onChange={event => onRoutingAllowLongWalkChange(event.currentTarget.checked)} />
        </label>}
      </div>
    </div> : null}
    </div>
    {transit && routingNetwork?.error ? <p className="routing-setup-note" role="alert">{routingNetwork.error}</p> : null}
    {!publicRouting && (transit || collapsed) ? <footer className="routing-setup-summary">{collapsed ? <strong>{whenSummary}</strong> : null}{transit ? <span>{summary}</span> : bike ? <span>{routingBike.profile} · {routingBike.speedKph} km/h{routingBike.maxLts ? ` · LTS ≤${routingBike.maxLts}` : ''}</span> : null}</footer> : null}
  </section>
}

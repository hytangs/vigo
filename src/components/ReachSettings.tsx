import { BikeRoutingSettings } from './BikeRoutingSettings'
import { ReachAreaCurve, reachWithin } from './ReachAreaCurve'
import { reachExtent } from '../app/reachExtent'
import type { ReachResult, ScenarioView } from '../reach'
import { reachBudget } from '../reachAt'
import type { ReachTravelMode } from '../state/analyze'
import type { RoutingBikeOptions } from '../routingModel'
import { useId, useState, type CSSProperties } from 'react'
import type { RoutingTimePreference } from '../routingModel'

/** Keep incomplete edits local; only valid values enter a routing request. */
export function AnalysisNumberField({ label, value, min, max, unit, integer = false, optional = false, disabled = false, help, onChange }: {
  label: string; value: number | undefined; min: number; max: number; unit?: string
  integer?: boolean; optional?: boolean; disabled?: boolean; help?: string
  onChange: (value: number | undefined) => void
}) {
  const id = useId()
  const [edit, setEdit] = useState({ value, draft: value === undefined ? '' : String(value) })
  // Synchronize slider/parent changes during rendering so a delayed effect cannot
  // overwrite a newer keystroke or display the previous budget for another frame.
  if (!Object.is(edit.value, value)) setEdit({ value, draft: value === undefined ? '' : String(value) })
  return <div className="reach-number-field">
    <label className="reach-field reach-setting-row" htmlFor={id}>
      <span>{label}</span>
      <span className="reach-number-input">
        <input id={id} type="number" inputMode={integer ? 'numeric' : 'decimal'}
          value={edit.draft} min={min} max={max} step={integer ? 1 : 'any'} required={!optional}
          placeholder={optional ? 'Automatic' : undefined} disabled={disabled}
          aria-describedby={help ? `${id}-help` : undefined}
          onChange={event => {
            const raw = event.currentTarget.value
            setEdit({ value, draft: raw })
            if (!raw.trim()) { if (optional && !event.currentTarget.validity.badInput) onChange(undefined); return }
            const number = Number(raw)
            if (Number.isFinite(number) && number >= min && number <= max && (!integer || Number.isInteger(number)) && number !== value) onChange(number)
          }}
          onBlur={event => {
            if (!event.currentTarget.validity.valid) setEdit({ value, draft: value === undefined ? '' : String(value) })
          }} />
        {unit ? <span aria-hidden="true">{unit}</span> : null}
      </span>
    </label>
    {help ? <small id={`${id}-help`}>{help}</small> : null}
  </div>
}

const reachBudgetPresets = [15, 30, 45, 60, 90, 120]

export function ReachSettings({ travelMode = 'transit', bike = {profile:'balanced',speedKph:18}, onBikeChange, timePreference = 'depart', cutoffMinutes, analysis, view = 'baseline', maxWalkKm, walkSpeedKph, maxTransfers, surfaceSampling, hasScenarioChanges,
  onCutoffChange, onMaxWalkKmChange, onWalkSpeedChange, onMaxTransfersChange, onSurfaceSamplingChange }: {
  travelMode?: ReachTravelMode
  bike?: RoutingBikeOptions; onBikeChange?: (value: RoutingBikeOptions) => void
  timePreference?: RoutingTimePreference
  /** The time shown, and the time to ask for when there is no answer yet. */
  cutoffMinutes: number
  /** The answer the time slider moves through. */
  analysis?: ReachResult | null; view?: ScenarioView
  maxWalkKm: number; walkSpeedKph: number; maxTransfers?: number
  surfaceSampling: 'street' | 'cell-center'; hasScenarioChanges: boolean
  onCutoffChange: (value: number) => void; onMaxWalkKmChange: (value: number) => void
  onWalkSpeedChange: (value: number) => void; onMaxTransfersChange?: (value: number | undefined) => void
  onSurfaceSamplingChange?: (value: 'street' | 'cell-center') => void
}) {
  // Arrive-by walks first to transit; depart-at walks last from it.
  const arriveBy = timePreference === 'arrive'
  // An answer holds every time up to the one asked for, so the slider then runs
  // to that time and asks nothing; a longer time starts a new question.
  const answer = analysis?.surface.mapTimes && reachBudget(analysis) > 1 ? analysis : null
  const longest = answer ? reachBudget(answer) : 240
  const gridText = (mode: 'drive' | 'bike') => {
    const { radiusKm, cellMeters } = reachExtent(mode, answer ? longest : cutoffMinutes, bike)
    return `about ${cellMeters < 1000 ? `${Math.round(cellMeters / 10) * 10} m` : `${(cellMeters / 1000).toFixed(1)} km`} apart within ${Math.round(radiusKm)} km`
  }
  return <section className="reach-settings-list" aria-label="Travel limits">
    {travelMode === 'walk' ? <small>Walks along streets and paths as far as the time budget allows, without transit.</small> : null}
    {travelMode === 'drive' ? <small>Road-speed estimates, without live traffic. Routes {arriveBy ? 'from' : 'to'} grid points {gridText('drive')} of the {arriveBy ? 'destination' : 'origin'}, as far as the time budget can drive.</small> : null}
    {travelMode === 'bike' ? <><BikeRoutingSettings value={bike} onChange={onBikeChange} arrive={arriveBy} /><small>Routes {arriveBy ? 'from' : 'to'} grid points {gridText('bike')}, as far as the time budget can cycle. Times include cycling, pushing and endpoint walks.</small></> : null}
    <div className="reach-time-budget">
      <AnalysisNumberField label="Time budget" value={cutoffMinutes} min={1} max={240} unit="min"
        onChange={value => { if (value !== undefined) onCutoffChange(value) }} />
      {answer ? <ReachAreaCurve analysis={answer} view={view} minutes={cutoffMinutes} /> : null}
      <input className="reach-budget-slider" type="range" min={1} max={longest} step={0.25} value={cutoffMinutes}
        style={{ '--range-progress': `${(cutoffMinutes - 1) / (longest - 1) * 100}%` } as CSSProperties}
        aria-label="Adjust time budget" aria-valuetext={`${cutoffMinutes} minutes${answer ? `, ${reachWithin(answer, view, cutoffMinutes)}` : ''}`}
        onChange={event => onCutoffChange(Number(event.currentTarget.value))} />
      <div className="studio-tabs reach-budget-presets" role="group" aria-label="Time budget presets">
        {reachBudgetPresets.map(minutes => (
          <button key={minutes} type="button" aria-pressed={cutoffMinutes === minutes} onClick={() => onCutoffChange(minutes)}>
            {minutes < 60 ? `${minutes}m` : `${minutes / 60}h`}
          </button>
        ))}
      </div>
    </div>
    {travelMode === 'transit' ? <details className="studio-disclosure is-compact reach-advanced">
      <summary><span>Limits & method</span><b>{maxTransfers === undefined ? 'Auto rides' : `≤ ${maxTransfers + 1} ride${maxTransfers ? 's' : ''}`} · {maxWalkKm} km walk</b></summary>
      <div className="reach-walking-settings">
        {onMaxTransfersChange ? <AnalysisNumberField label="Maximum transit rides" value={maxTransfers === undefined ? undefined : maxTransfers + 1}
          min={1} max={32} integer optional help="1 ride means no transfers. Leave empty for automatic."
          onChange={value => onMaxTransfersChange(value === undefined ? undefined : value - 1)} /> : null}
        <AnalysisNumberField label={arriveBy ? 'First walk limit' : 'Final walk limit'} value={maxWalkKm} min={0.2} max={5} unit="km"
          onChange={value => { if (value !== undefined) onMaxWalkKmChange(value) }} />
        <AnalysisNumberField label="Walking speed" value={surfaceSampling === 'cell-center' ? 4.8 : walkSpeedKph} min={1} max={8} unit="km/h" disabled={surfaceSampling === 'cell-center'}
          onChange={value => { if (value !== undefined) onWalkSpeedChange(value) }} />
        {onSurfaceSamplingChange ? <label className="reach-field reach-setting-method">
          <span>Area calculation</span>
          <select value={surfaceSampling} onChange={event => onSurfaceSamplingChange(event.currentTarget.value as 'street' | 'cell-center')}>
            <option value="street">Reachable streets</option>
            <option value="cell-center" disabled={hasScenarioChanges}>{arriveBy ? 'Routes from grid points' : 'Routes to grid points'}</option>
          </select>
          <small>{surfaceSampling === 'cell-center' ? `Routes ${arriveBy ? 'from' : 'to'} each cell centre, walking at 4.8 km/h.` : 'Counts a cell when part of a street is reachable. Includes service changes.'}</small>
        </label> : null}
      </div>
    </details> : null}
    {travelMode === 'walk' ? <AnalysisNumberField label="Walking speed" value={walkSpeedKph} min={1} max={8} unit="km/h" onChange={value => { if (value !== undefined) onWalkSpeedChange(value) }} /> : null}
    {travelMode === 'bike' ? <><AnalysisNumberField label="Endpoint walk limit" value={maxWalkKm} min={0.2} max={5} unit="km" onChange={value => { if (value !== undefined) onMaxWalkKmChange(value) }} /><AnalysisNumberField label="Endpoint walking speed" value={walkSpeedKph} min={1} max={8} unit="km/h" onChange={value => { if (value !== undefined) onWalkSpeedChange(value) }} /></> : null}
  </section>
}

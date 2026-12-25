import { Maximize, Minimize, Minus, X, type LucideIcon } from 'lucide-react'
import { useEffect, useState } from 'react'
import { drawsWindowControls, sendWindowCommand, subscribeWindowState } from '../../app/desktopBridge'

function WindowButton({ label, icon: Icon, size, command, disabled }: {
  label: string
  icon: LucideIcon
  size: number
  command: Parameters<typeof sendWindowCommand>[0]
  disabled?: boolean
}) {
  return (
    <button type="button" className="kit-icon-button" data-command={command} aria-label={label} title={label} disabled={disabled}
      onClick={() => sendWindowCommand(command)}>
      <Icon size={size} strokeWidth={1.8} aria-hidden="true" />
    </button>
  )
}

/** The macOS window's controls, above every layer so that a dialog never hides them. */
export function WindowControls() {
  const [fullScreen, setFullScreen] = useState(false)
  useEffect(() => subscribeWindowState((state) => setFullScreen(state.fullScreen)), [])
  if (!drawsWindowControls()) return null
  return (
    <div role="group" className="window-controls" aria-label="Window">
      {/* macOS cannot minimize a full-screen window. */}
      <WindowButton label="Minimize" icon={Minus} size={16} command="minimize" disabled={fullScreen} />
      <WindowButton label={fullScreen ? 'Exit full screen' : 'Full screen'} icon={fullScreen ? Minimize : Maximize} size={14} command="toggleFullScreen" />
      <WindowButton label="Close" icon={X} size={16} command="close" />
    </div>
  )
}

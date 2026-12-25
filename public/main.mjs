import {
  app,
  BrowserWindow,
  dialog,
  ipcMain,
  Menu,
  nativeTheme,
  net,
  protocol,
  shell,
  utilityProcess,
} from 'electron'
import { engineEnvironment } from './engine-environment.mjs'
import fs from 'node:fs/promises'
import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import path from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

app.setName('VIGO Studio')
app.setPath('userData', path.join(app.getPath('appData'), 'VIGO'))
// Bound replaceable web/tile cache independently of City data and saved runs.
app.commandLine.appendSwitch('disk-cache-size', String(64 * 1024 * 1024))

// Keep one bounded launch trace, without request bodies or City paths. Writes
// are asynchronous and never gate the window, Engine, or routing requests.
const launchStarted = performance.now()
const launchLogPath = path.join(app.getPath('userData'), 'startup.jsonl')
let launchLog = Promise.resolve()
const launchRequests = new Set()
function recordLaunch(phase, details = {}) {
  const entry = JSON.stringify({ phase, elapsedMs: Math.round(performance.now() - launchStarted), ...details }) + '\n'
  launchLog = launchLog.then(() => fs.appendFile(launchLogPath, entry)).catch(() => {})
}

const studioScheme = 'vigo'
const studioOrigin = `${studioScheme}://studio`
const requestTimeoutMs = 15 * 60 * 1_000
const moduleDirectory = path.dirname(fileURLToPath(import.meta.url))
const sourceRoot = path.resolve(moduleDirectory, '..')
const applicationRoot = app.isPackaged ? app.getAppPath() : sourceRoot
const publicRoot = path.join(applicationRoot, 'public')
const serverRoot = app.isPackaged
  ? path.join(applicationRoot, 'server')
  : path.join(applicationRoot, 'src', 'server')
const serverPath = path.join(serverRoot, 'vigo-api.mjs')
const nativeKernelPath = app.isPackaged
  ? path.join(serverRoot, 'vigo-routing-kernel.node')
  : path.join(applicationRoot, 'crates', 'vigo-runtime', 'vigo-routing-kernel.node')
const preloadPath = path.join(moduleDirectory, 'preload.cjs')
const studioIconPath = path.join(publicRoot, 'icons', 'VIGOIcon.png')

let mainWindow = null
let engine = null
let engineReady = null
let restartTimer = null
let engineStarts = []
let engineAdmissions = 0
let engineSequence = 0
let quitting = false
const pendingRequests = new Map()

protocol.registerSchemesAsPrivileged([{
  scheme: studioScheme,
  privileges: {
    standard: true,
    secure: true,
    supportFetchAPI: true,
    corsEnabled: true,
    stream: true,
    codeCache: true,
  },
}])

function isInside(parent, child) {
  const relative = path.relative(parent, child)
  return relative === '' || (!relative.startsWith('..') && !path.isAbsolute(relative))
}

async function studioAsset(pathname) {
  let relativePath
  try {
    relativePath = decodeURIComponent(pathname).replace(/^\/+/, '')
  } catch {
    return null
  }
  if (!relativePath || relativePath.endsWith('/')) relativePath += 'index.html'
  let candidate = path.resolve(publicRoot, relativePath)
  if (!isInside(publicRoot, candidate)) return null

  let fileStats = await fs.stat(candidate).catch(() => null)
  if (fileStats?.isDirectory()) {
    candidate = path.join(candidate, 'index.html')
    fileStats = await fs.stat(candidate).catch(() => null)
  }
  if (fileStats?.isFile()) return candidate

  if (!path.extname(relativePath)) {
    const indexPath = path.join(publicRoot, 'index.html')
    const indexStats = await fs.stat(indexPath).catch(() => null)
    if (indexStats?.isFile()) return indexPath
  }
  return null
}

function responseHeaders(rawHeaders = {}) {
  const headers = new Headers()
  for (const [name, rawValue] of Object.entries(rawHeaders)) {
    if (['connection', 'content-length', 'transfer-encoding'].includes(name.toLowerCase())) continue
    const values = Array.isArray(rawValue) ? rawValue : [rawValue]
    for (const value of values) {
      if (value !== undefined) headers.append(name, String(value))
    }
  }
  return headers
}

function failPendingRequests(error) {
  for (const entry of pendingRequests.values()) {
    clearTimeout(entry.timeout)
    entry.signal?.removeEventListener('abort', entry.abort)
    entry.reject(error)
  }
  pendingRequests.clear()
}


function scheduleEngineRestart() {
  if (quitting || restartTimer || engineStarts.filter(time => Date.now() - time < 60_000).length >= 3) return
  restartTimer = setTimeout(() => {
    restartTimer = null
    void startEngine().catch(error => console.error(error.message))
  }, Math.min(4_000, 250 * 2 ** engineStarts.length))
}

function startEngine() {
  if (engine) return engineReady

  if (quitting) return Promise.reject(new Error('VIGO Studio is closing.'))
  engineStarts = engineStarts.filter(time => Date.now() - time < 60_000)
  if (engineStarts.length >= 3) return Promise.reject(new Error('VIGO Engine repeatedly stopped. Wait one minute before retrying.'))
  engineStarts.push(Date.now())
  recordLaunch('engine-starting')
  clearTimeout(restartTimer)
  restartTimer = null
  let resolveReady, rejectReady
  engineReady = new Promise((resolve, reject) => { resolveReady = resolve; rejectReady = reject })
  // Automatic restarts may have no caller waiting for startup.
  engineReady.catch(() => {})
  const startupTimeout = setTimeout(() => {
    recordLaunch('engine-start-timeout')
    rejectReady(new Error('VIGO Engine did not start within 30 seconds.'))
    child.kill()
  }, 30_000)

  let child
  try { child = utilityProcess.fork(serverPath, [], {
    cwd: applicationRoot,
    env: { ...engineEnvironment({ isPackaged: app.isPackaged, env: process.env, nativeKernelPath }), VIGO_CONFIG_DIR: app.getPath('userData') },
    serviceName: 'VIGO Engine',
    stdio: 'pipe',
  }) } catch (error) {
    clearTimeout(startupTimeout)
    rejectReady(error)
    scheduleEngineRestart()
    return engineReady
  }
  engine = child
  child.stdout?.on('data', (chunk) => process.stdout.write(`[engine] ${chunk}`))
  child.stderr?.on('data', (chunk) => process.stderr.write(`[engine] ${chunk}`))
  child.on('message', (message) => {
    if (engine !== child) return
    if (message?.type === 'vigo-api-ready') {
      clearTimeout(startupTimeout)
      recordLaunch('engine-ready')
      resolveReady(message)
      return
    }
    if (message?.type !== 'vigo-api-response') return
    const id = String(message.id ?? '')
    const entry = pendingRequests.get(id)
    if (!entry) return
    pendingRequests.delete(id)
    clearTimeout(entry.timeout)
    entry.signal?.removeEventListener('abort', entry.abort)
    if (message.error || !Number(message.status)) {
      entry.reject(new Error(String(message.error || 'VIGO Engine request failed.')))
      return
    }
    entry.resolve(message)
  })
  child.on('error', (error) => {
    if (engine !== child) return
    clearTimeout(startupTimeout)
    rejectReady(error)
    failPendingRequests(error)
    child.kill()
  })
  child.on('exit', (code) => {
    if (engine !== child) return
    clearTimeout(startupTimeout)
    const error = new Error(`VIGO Engine stopped with status ${code}.`)
    rejectReady(error)
    failPendingRequests(error)
    engine = null
    if (!quitting) {
      console.error(`${error.message} Pending requests failed.`)
      scheduleEngineRestart()
    }
  })
  return engineReady
}

async function requestEngine(request, signal) {
  if (engineAdmissions >= 128) throw new Error('VIGO Engine has too many pending requests. Retry shortly.')
  engineAdmissions += 1
  const pathname = String(request.path ?? '').split('?')[0]
  const phase = pathname === '/api/health' ? 'health'
    : pathname === '/api/projects' && request.method === 'GET' ? 'city-list'
    : /^\/api\/projects\/[^/]+$/.test(pathname) && request.method === 'GET' ? (String(request.path).includes('detail=catalog') ? 'city-catalog' : 'city-open')
    : pathname.includes('/network-tiles/') ? 'first-transit-tile'
    : pathname.endsWith('/national-ready') ? 'first-routing-readiness'
    : pathname.endsWith('/routing-residency') ? 'first-city-preparation'
    : pathname.endsWith('/national-route') ? 'first-route' : null
  const trace = phase && !launchRequests.has(phase)
  if (trace) launchRequests.add(phase)
  const started = performance.now()
  try {
    const result = await dispatchEngine(request, signal)
    if (trace) recordLaunch(phase, { requestMs: Math.round(performance.now() - started), status: result.status })
    return result
  } catch (error) {
    if (trace) recordLaunch(phase, { requestMs: Math.round(performance.now() - started), failed: true })
    throw error
  } finally { engineAdmissions -= 1 }
}

async function dispatchEngine(request, signal) {
  if (signal?.aborted) throw signal.reason ?? new DOMException('Request aborted.', 'AbortError')
  await startEngine()
  if (!engine) throw new Error('VIGO Engine is not running.')
  if (signal?.aborted) throw signal.reason ?? new DOMException('Request aborted.', 'AbortError')

  const id = `${process.pid}-${++engineSequence}`
  return new Promise((resolve, reject) => {
    const finishWithError = (error) => {
      const entry = pendingRequests.get(id)
      if (!entry) return
      pendingRequests.delete(id)
      clearTimeout(entry.timeout)
      entry.signal?.removeEventListener('abort', entry.abort)
      reject(error)
    }
    const timeout = setTimeout(() => {
      engine?.postMessage({ type: 'vigo-api-cancel', id })
      finishWithError(new Error('VIGO Engine request exceeded 15 minutes.'))
    }, requestTimeoutMs)
    const abort = () => {
      engine?.postMessage({ type: 'vigo-api-cancel', id })
      finishWithError(signal.reason ?? new DOMException('Request aborted.', 'AbortError'))
    }
    pendingRequests.set(id, { resolve, reject, timeout, signal, abort })
    signal?.addEventListener('abort', abort, { once: true })
    try {
      engine.postMessage({ type: 'vigo-api-request', id, ...request })
    } catch (error) {
      finishWithError(error)
    }
  })
}

async function handleStudioProtocol(request) {
  const url = new URL(request.url)
  if (url.host !== 'studio') return new Response('Not found', { status: 404 })

  if (url.pathname.startsWith('/api/')) {
    const method = request.method.toUpperCase()
    const bodyBytes = ['GET', 'HEAD'].includes(method)
      ? undefined
      : new Uint8Array(await request.arrayBuffer())
    let result
    try {
      result = await requestEngine({
        path: `${url.pathname}${url.search}`,
        method,
        headers: Object.fromEntries(request.headers.entries()),
        ...(bodyBytes?.byteLength ? { bodyBytes } : {}),
      }, request.signal)
    } catch (error) {
      return Response.json({ error: error instanceof Error ? error.message : 'VIGO Engine is unavailable.' }, { status: 503 })
    }
    const body = result.bodyBytes instanceof Uint8Array
      ? result.bodyBytes
      : typeof result.bodyBase64 === 'string'
        ? Buffer.from(result.bodyBase64, 'base64')
        : Buffer.from(String(result.body ?? ''))
    return new Response([204, 205, 304].includes(Number(result.status)) ? null : body, {
      status: Number(result.status),
      headers: responseHeaders(result.headers),
    })
  }

  const filePath = await studioAsset(url.pathname)
  if (!filePath) return new Response('Not found', { status: 404 })
  return net.fetch(pathToFileURL(filePath).toString())
}

function trustedRenderer(event) {
  try {
    const url = new URL(event.senderFrame?.url ?? '')
    return url.protocol === `${studioScheme}:` && url.host === 'studio' && event.senderFrame?.top === event.senderFrame
  } catch {
    return false
  }
}

function sendDesktopEvent(name, detail = {}) {
  if (!mainWindow || mainWindow.isDestroyed()) return
  mainWindow.webContents.send('vigo-desktop-event', name, detail)
}

function sendWindowState() {
  sendDesktopEvent('window', { fullScreen: mainWindow?.isFullScreen() === true })
}

// Studio draws its own window controls on macOS.
const windowCommands = {
  minimize: (window) => window.minimize(),
  toggleFullScreen: (window) => window.setFullScreen(!window.isFullScreen()),
  close: (window) => window.close(),
  state: sendWindowState,
}

async function chooseDirectory() {
  const result = await dialog.showOpenDialog(mainWindow, {
    title: 'Choose VIGO City Folder',
    buttonLabel: 'Use Folder',
    properties: ['openDirectory', 'createDirectory'],
  })
  return result.canceled ? '' : result.filePaths[0] ?? ''
}

async function chooseFile(kind, buttonLabel) {
  const gtfs = kind === 'gtfs'
  const result = await dialog.showOpenDialog(mainWindow, {
    title: gtfs ? 'Choose GTFS ZIP' : 'Choose OpenStreetMap PBF',
    buttonLabel: buttonLabel ?? (gtfs ? 'Index GTFS' : 'Index Streets'),
    properties: ['openFile'],
    filters: gtfs
      ? [{ name: 'GTFS', extensions: ['zip'] }]
      : [{ name: 'OpenStreetMap', extensions: ['pbf'] }],
  })
  return result.canceled ? '' : result.filePaths[0] ?? ''
}

const openVtfsZip = target => promisify(execFile)('/usr/bin/open', ['-b', 'app.vtfs.studio', target], { timeout: 10000 })

function installDesktopBridge() {
  // Only the system picker supplies the path. The renderer cannot ask the
  // desktop process to send an arbitrary file or a prior upload to VTFS.
  ipcMain.handle('vigo-repair-gtfs', async event => {
    if (!trustedRenderer(event) || process.platform !== 'darwin') throw Error('Invalid VTFS request.')
    const target = await chooseFile('gtfs', 'Open in VTFS')
    if (!target) return 'cancelled'
    if (!/\.zip$/i.test(target)) throw Error('Choose a GTFS ZIP.')
    await openVtfsZip(target)
    return 'opened'
  })
  ipcMain.handle('vigo-send-vtfs', async (event, bytes, name) => {
    if (!trustedRenderer(event) || process.platform !== 'darwin' || !(bytes instanceof Uint8Array) || bytes.length > 1024 ** 3) throw Error('Invalid VTFS handoff.')
    const filename = path.basename(String(name)).replace(/[^\p{L}\p{N} ._-]/gu, '-').slice(0, 140)
    const saved = await dialog.showSaveDialog(mainWindow, { title: 'Send timetable to VTFS', defaultPath: filename + '.vigo-gtfs.zip',
      filters: [{ name: 'VTFS scenario timetable', extensions: ['zip'] }] })
    if (saved.canceled) return 'Cancelled.'
    const target = saved.filePath
    await fs.writeFile(target, bytes)
    try { await openVtfsZip(target) }
    catch { return 'ZIP saved. Use Import GTFS in VTFS to open it.' }
    return 'ZIP saved and sent to VTFS. Older versions can open it with Import GTFS.'
  })
  ipcMain.on('vigo-desktop-message', async (event, message) => {
    if (!trustedRenderer(event) || !message || typeof message !== 'object') return
    const action = String(message.action ?? '')
    if (action === 'window') {
      if (mainWindow && Object.hasOwn(windowCommands, message.command)) windowCommands[message.command](mainWindow)
      return
    }
    if (action === 'chooseHomeFolder') {
      const selectedPath = await chooseDirectory()
      sendDesktopEvent('folder', { path: selectedPath, cancelled: !selectedPath })
      return
    }
    if (action === 'chooseGtfsFile' || action === 'chooseOsmFile') {
      const kind = action === 'chooseGtfsFile' ? 'gtfs' : 'osm'
      const selectedPath = await chooseFile(kind)
      sendDesktopEvent('file', { path: selectedPath, kind, cancelled: !selectedPath })
      return
    }
    if (action === 'setChromeState') {
      const appearance = message.appearance === 'dark' ? 'dark' : 'light'
      nativeTheme.themeSource = appearance
      const menu = Menu.getApplicationMenu()
      const chooseCity = menu?.getMenuItemById('choose-city')
      const settings = menu?.getMenuItemById('settings')
      if (chooseCity) chooseCity.enabled = message.canChooseCity === true
      if (settings) settings.enabled = message.canOpenSettings === true
      if (mainWindow && typeof message.title === 'string') {
        mainWindow.setTitle(message.title.trim() || 'VIGO Studio')
      }
      return
    }
    if (action === 'mapReady' && !launchRequests.has('first-map-render')) {
      launchRequests.add('first-map-render')
      recordLaunch('first-map-render', {
        routeFeatures: Number(message.routeFeatures) || 0,
        stopFeatures: Number(message.stopFeatures) || 0,
        timings: Object.fromEntries(Object.entries(message.timings ?? {})
          .filter(([key, value]) => /Ms$/.test(key) && Number.isFinite(value))),
      })
    }
    if (['mapPhase', 'mapReady', 'mapFailed'].includes(action)) {
      console.log(`VIGO_${action.toUpperCase()} ${JSON.stringify(message)}`)
    }
  })
}

function installMenu() {
  const sendCommand = (command) => sendDesktopEvent('command', { command })
  const template = [
    {
      label: 'VIGO Studio',
      submenu: [
        { role: 'about' },
        { id: 'settings', enabled: false, label: 'Settings…', accelerator: 'CmdOrCtrl+,', click: () => sendCommand('openSettings') },
        { type: 'separator' },
        { role: 'hide' },
        { role: 'hideOthers' },
        { role: 'unhide' },
        { type: 'separator' },
        { role: 'quit' },
      ],
    },
    {
      label: 'File',
      submenu: [
        { id: 'choose-city', enabled: false, label: 'Choose City', accelerator: 'CmdOrCtrl+O', click: () => sendCommand('chooseCity') },
        { type: 'separator' },
        { role: 'close' },
      ],
    },
    {
      label: 'Edit',
      submenu: [
        { role: 'undo' },
        { role: 'redo' },
        { type: 'separator' },
        { role: 'cut' },
        { role: 'copy' },
        { role: 'paste' },
        { role: 'selectAll' },
      ],
    },
    {
      role: 'windowMenu',
      submenu: [
        { role: 'minimize' },
        { role: 'zoom' },
        { role: 'togglefullscreen' },
        ...(process.platform === 'darwin' ? [
          { type: 'separator' },
          { role: 'front' },
        ] : [
          { role: 'close' },
        ]),
      ],
    },
  ]
  Menu.setApplicationMenu(Menu.buildFromTemplate(template))
}

function createWindow() {
  mainWindow = new BrowserWindow({
    width: 1440,
    height: 900,
    minWidth: 1180,
    minHeight: 760,
    show: false,
    title: 'VIGO Studio',
    icon: studioIconPath,
    ...(process.platform === 'darwin' ? { titleBarStyle: 'hidden' } : {}),
    backgroundColor: '#f3f4f3',
    webPreferences: {
      preload: preloadPath,
      contextIsolation: true,
      nodeIntegration: false,
      sandbox: true,
      webSecurity: true,
    },
  })
  if (process.platform === 'darwin') {
    mainWindow.setWindowButtonVisibility(false)
    mainWindow.on('enter-full-screen', sendWindowState)
    mainWindow.on('leave-full-screen', sendWindowState)
  }
  mainWindow.webContents.setWindowOpenHandler(({ url }) => {
    if (/^https?:\/\//iu.test(url)) void shell.openExternal(url)
    return { action: 'deny' }
  })
  mainWindow.webContents.on('will-navigate', (event, targetUrl) => {
    if (targetUrl.startsWith(`${studioOrigin}/`)) return
    event.preventDefault()
    if (/^https?:\/\//iu.test(targetUrl)) void shell.openExternal(targetUrl)
  })
  mainWindow.webContents.on('did-fail-load', (_event, code, description, targetUrl) => {
    console.error(`VIGO_STUDIO_LOAD_FAILED code=${code} url=${targetUrl} ${description}`)
  })
  mainWindow.webContents.once('did-finish-load', () => {
    recordLaunch('window-loaded')
    console.log(`VIGO_STUDIO_READY ${studioOrigin}/`)
  })
  mainWindow.once('ready-to-show', () => {
    recordLaunch('window-shown')
    mainWindow?.show()
    mainWindow?.focus()
  })
  mainWindow.on('closed', () => { mainWindow = null })
  void mainWindow.loadURL(`${studioOrigin}/`)
}

async function startStudio() {
  launchLog = fs.mkdir(app.getPath('userData'), { recursive: true })
    .then(() => fs.writeFile(launchLogPath, '')).catch(() => {})
  recordLaunch('app-ready', { version: app.getVersion(), at: new Date().toISOString() })
  if (process.platform === 'darwin') app.dock.setIcon(studioIconPath)
  protocol.handle(studioScheme, handleStudioProtocol)
  installDesktopBridge()
  installMenu()
  createWindow()
  void startEngine().catch(error => console.error(error.message))
}

const hasSingleInstance = app.requestSingleInstanceLock()
if (!hasSingleInstance) app.quit()

app.on('second-instance', () => {
  if (!mainWindow) return
  if (mainWindow.isMinimized()) mainWindow.restore()
  mainWindow.show()
  mainWindow.focus()
})
app.on('window-all-closed', () => app.quit())
app.on('before-quit', () => {
  quitting = true
  clearTimeout(restartTimer)
  failPendingRequests(new Error('VIGO Studio is closing.'))
  engine?.kill()
  engine = null
})

if (hasSingleInstance) {
  app.whenReady().then(startStudio).catch((error) => {
    dialog.showErrorBox('Unable to open VIGO Studio', error instanceof Error ? error.message : String(error))
    app.quit()
  })
}

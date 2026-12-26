import { runElectronCheck } from './helpers/electron-check.mjs'
if (process.platform !== 'darwin') {
  console.log('Only the macOS window draws its own controls. Skipped.')
  process.exit(0)
}
const main = new URL('../public/main.mjs', import.meta.url).href
await runElectronCheck(`
await import(${JSON.stringify(main)});
await app.whenReady();
const window = await until(() => BrowserWindow.getAllWindows()[0]);
await until(() => !window.webContents.isLoading());
const read = code => window.webContents.executeJavaScript(code);
const controls = () => read('[...document.querySelectorAll(".window-controls button")].map(button => button.ariaLabel + (button.disabled ? " off" : "")).join()');
const press = command => read('document.querySelector(".window-controls [data-command=' + command + ']").click()');
assert.equal(await until(controls), 'Minimize,Full screen,Close');
assert(await read('Boolean(document.querySelector(".topbar-mark-button .vigo-brand-mark").getClientRects().length)'), 'The mark starts the bar');
assert(await read('[...document.querySelectorAll(".window-controls button")].every(button => { const box = button.getBoundingClientRect(); return button.contains(document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2)) })'), 'Nothing covers the controls');
// A real full-screen window needs a display session of its own.
let fullScreen = false;
window.isFullScreen = () => fullScreen;
window.setFullScreen = value => { fullScreen = value; window.emit(value ? 'enter-full-screen' : 'leave-full-screen'); };
await press('toggleFullScreen');
assert(await until(async () => await controls() === 'Minimize off,Exit full screen,Close'));
await press('toggleFullScreen');
assert(await until(async () => await controls() === 'Minimize,Full screen,Close'));
let minimized = 0, closed = 0;
window.minimize = () => { minimized += 1; };
window.on('close', event => { if (!closed++) event.preventDefault(); });
await press('minimize');
await press('close');
assert(await until(() => minimized === 1 && closed === 1));
`)
console.log('Window controls: minimize, full screen and close reach the macOS window, and a full-screen window cannot be minimized.')

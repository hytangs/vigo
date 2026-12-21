import { createViteTestServer as createServer } from './helpers/vite-test-server.mjs'
import react from '@vitejs/plugin-react'
import electronPath from 'electron'
import { spawn } from 'node:child_process'
import fs from 'node:fs/promises'
import path from 'node:path'
import { checkDirectory } from './helpers/check-directory.mjs'

const root = path.resolve(import.meta.dirname, '..')
const directory = await checkDirectory(root, 'city-workspace-runtime-')
const fixture = `import '/test/fixtures/city-workspace.tsx';`
const server = await createServer({ root, cacheDir: path.join(directory, 'vite-cache'), configFile: false, plugins: [react(), {
  name: 'navigation-fixture',
  resolveId(id) { if (id === '/navigation-fixture.js' || id === '/app-settings-fixture.js') return id },
  load(id) { if (id === '/navigation-fixture.js') return fixture; if (id === '/app-settings-fixture.js') return `import '/test/fixtures/app-settings.tsx';` },
  configureServer(vite) { vite.middlewares.use(async (req, res, next) => {
    if (!['/navigation-fixture.html', '/app-settings-fixture.html'].includes(req.url)) return next()
    res.setHeader('Content-Type', 'text/html')
    res.end(await vite.transformIndexHtml(req.url, '<!doctype html><html lang="en"><head><title>VIGO Studio</title></head><body><div id="root"></div><script type="module" src="'+(req.url === '/app-settings-fixture.html' ? '/app-settings-fixture.js' : '/navigation-fixture.js')+'"></script></body></html>'))
  }) },
}], server: { host: '127.0.0.1', port: 0 }, optimizeDeps: { include: ['react', 'react-dom/client'] } })
await server.listen()
if (process.env.VIGO_UI_PREVIEW === '1') {
 console.log('City workspace fixture: http://127.0.0.1:' + server.httpServer.address().port + '/navigation-fixture.html')
 await new Promise(() => {})
}
const main = path.join(directory, 'main.cjs')
await fs.writeFile(main, `const {app,BrowserWindow}=require('electron');const fs=require('node:fs');
const {layoutFrame,resizeLayout}=require(${JSON.stringify(path.join(root, 'test/helpers/layout-frame.cjs'))});
app.disableHardwareAcceleration();
app.setPath('userData',${JSON.stringify(path.join(directory, 'profile'))});
app.whenReady().then(async()=>{try{
 const window=new BrowserWindow({show:false,width:1280,height:900,webPreferences:{offscreen:true,backgroundThrottling:false,sandbox:true,contextIsolation:true,nodeIntegration:false}});
 await window.loadURL(${JSON.stringify(`http://127.0.0.1:${server.httpServer.address().port}/navigation-fixture.html`)});
 await window.webContents.executeJavaScript('new Promise((resolve,reject)=>{const timer=setInterval(()=>{if(window.checkCities){clearInterval(timer);resolve()}},20);setTimeout(()=>{clearInterval(timer);reject(Error("Fixture timed out"))},15000)})');
 // The first offscreen paint can still show the previous tab after a view switch.
 const captureView=async()=>{await layoutFrame(window);return window.webContents.capturePage(undefined,{stayHidden:true})};
 const behavior={cities:await window.webContents.executeJavaScript('window.checkCities()'),settings:await window.webContents.executeJavaScript('window.checkSettings()'),streetAccess:await window.webContents.executeJavaScript('window.checkStreetAccess()')};
 const results=[];
 for(const [width,height] of [[320,640],[390,844],[760,708],[1280,900]]){
  await resizeLayout(window,width,height);
  for(const view of ['cities','settings','imports'])for(const dark of view==='imports'?[false,true]:[false])results.push(await window.webContents.executeJavaScript('window.checkLayout('+JSON.stringify(view)+','+dark+')'));
  for(const dark of [false,true])results.push(await window.webContents.executeJavaScript('window.checkDocumentation('+dark+')'));
 }
 await window.webContents.executeJavaScript('window.checkLayout("cities")');
 fs.writeFileSync(${JSON.stringify(path.join(directory, 'cities.png'))},(await captureView()).toPNG());
 await window.webContents.executeJavaScript('window.checkLayout("settings",true)');
 const screenshot=await captureView();
 if(screenshot.isEmpty())throw Error('Layout fixture screenshot is empty');
 fs.writeFileSync(${JSON.stringify(path.join(directory, 'settings-dark.png'))},screenshot.toPNG());
 await resizeLayout(window,390,844);
 await window.webContents.executeJavaScript('window.checkLayout("imports",true)');
 fs.writeFileSync(${JSON.stringify(path.join(directory, 'street-access-dark.png'))},(await captureView()).toPNG());
 await window.loadURL(${JSON.stringify(`http://127.0.0.1:${server.httpServer.address().port}/app-settings-fixture.html`)});
 await window.webContents.executeJavaScript('new Promise((resolve,reject)=>{const timer=setInterval(()=>{if(window.checkAppSettings){clearInterval(timer);resolve()}},20);setTimeout(()=>{clearInterval(timer);reject(Error("App fixture timed out"))},15000)})');
 const appBehavior=await window.webContents.executeJavaScript('window.checkAppSettings()');
 console.log(JSON.stringify({passed:true,behavior,appBehavior,results}));app.exit(0);
}catch(error){console.error(error);app.exit(1)}});`)
try {
  const env = { ...process.env }; delete env.ELECTRON_RUN_AS_NODE
  const child = spawn(electronPath, [...(process.platform === 'linux' && process.env.CI ? ['--no-sandbox'] : []), main], { env, stdio: 'inherit' })
  const timeout = setTimeout(() => child.kill(), 60_000)
  try { const code = await new Promise((resolve, reject) => { child.once('error', reject); child.once('exit', resolve) }); if (code !== 0) throw new Error(`Navigation fixture exited ${code}`) }
  finally { clearTimeout(timeout) }
} finally {
  await server.close()
  await Promise.all(['vite-cache', 'profile'].map(name => fs.rm(path.join(directory, name), { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })))
}

import assert from 'node:assert/strict'
import { build } from 'vite'
import react from '@vitejs/plugin-react'
import electronPath from 'electron'
import { spawn } from 'node:child_process'
import fs from 'node:fs/promises'
import path from 'node:path'
import { DatabaseSync } from 'node:sqlite'
import { disposeNativeRoutingKernel, registerNativeTransitNetwork, releaseNativeTransitNetwork, renderNativeLocalBasemapTile, renderNativeTransitNetworkTile } from '../src/server/native-routing-kernel.mjs'
import { bundleNetworkScope, transitNetworkInput } from '../src/server/transit-network-tiles.mjs'

const root = path.resolve(import.meta.dirname, '..')
await fs.mkdir(path.join(root, 'temp'), { recursive: true })
const temporary = await fs.mkdtemp(path.join(root, 'temp', 'map-runtime-'))
const storePath = path.join(temporary, 'street-index.sqlite')
const networkKey = 'map-runtime-network'
let softwareLoader = null
try {
  await fs.writeFile(path.join(temporary, 'index.html'), '<div id="map" style="width:512px;height:512px"></div><script type="module" src="/fixture.mjs"></script>')
  // A minimal street index in the local basemap schema. The Rust kernel cuts
  // it into real MVT tiles, which the built Studio map loads through vigo://.
  const localMapFeatures = [
    { kind: 'water', rank: 1, geometry: { type: 'Polygon', coordinates: [[[-0.005,-0.005],[0.005,-0.005],[0.005,0.005],[-0.005,0.005],[-0.005,-0.005]], [[-0.001,-0.001],[-0.001,0.001],[0.001,0.001],[0.001,-0.001],[-0.001,-0.001]]] } },
    { kind: 'road', roadClass: 'primary', rank: 5, geometry: { type: 'LineString', coordinates: [[-0.005,0.006],[0.005,0.006]] } },
    { kind: 'river', rank: 2, geometry: { type: 'LineString', coordinates: [[-0.008,-0.01],[-0.008,0.01]] } },
  ]
  const store = new DatabaseSync(storePath)
  store.exec(`CREATE TABLE metadata(key TEXT PRIMARY KEY,value TEXT);
    CREATE TABLE map_features(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, road_class TEXT, rank INTEGER NOT NULL, min_zoom INTEGER NOT NULL, area REAL NOT NULL, vertices INTEGER NOT NULL, geometry TEXT NOT NULL);
    CREATE VIRTUAL TABLE map_features_rtree USING rtree(id,west,east,south,north,min_lod,max_lod,min_rank,max_rank,min_zoom,max_zoom);`)
  localMapFeatures.forEach((feature, index) => {
    const points = feature.geometry.type === 'Polygon' ? feature.geometry.coordinates.flat() : feature.geometry.coordinates
    const lon = points.map((point) => point[0]), lat = points.map((point) => point[1])
    store.prepare('INSERT INTO map_features VALUES(?,?,?,?,?,?,?,?)').run(index + 1, feature.kind, feature.roadClass ?? null, feature.rank, 0, 0, points.length, JSON.stringify(feature.geometry))
    store.prepare('INSERT INTO map_features_rtree VALUES(?,?,?,?,?,?,?,?,?,?,?)').run(index + 1, Math.min(...lon), Math.max(...lon), Math.min(...lat), Math.max(...lat), 0, 2, feature.rank, feature.rank, 0, 22)
  })
  store.prepare("INSERT INTO metadata VALUES('localBasemap',?)").run(JSON.stringify({ schemaVersion: 'vigo.local-basemap.v1', counts: { road: 1, water: 1, river: 1, coastline: 0 }, bounds: { west: -0.008, east: 0.005, south: -0.01, north: 0.01 } }))
  store.close()
  await fs.writeFile(path.join(temporary, 'fixture.mjs'), `
import { Map, AttributionControl } from '../../src/app/mapRuntime.ts';
import { checkCityFirstRender } from '../../test/fixtures/city-first-render.tsx';
window.checkCityFirstRender = checkCityFirstRender;
import 'maplibre-gl/dist/maplibre-gl.css';
import { setMapSourceData, setStreetMapSourceData } from '../../src/app/mapSourceUpdates.ts';
import { ensureVehicleMarkers, setVehicleGround } from '../../src/map/vehicleMarkers.ts';
import { baseCanvasColor, ensureLocalBasemapLayers, syncBasemap, removeLocalBasemap, installLocalBasemap } from '../../src/map/basemaps.ts';
import { applyLayerVisibility, ensureLayers } from '../../src/map/layers.ts';
import { routingLineFeatures } from '../../src/map/journeyFeatures.ts';
import { contextRouteFilter, contextRouteLayerId, installNetworkTiles, networkTileLayerId, removeNetworkTiles } from '../../src/map/networkTileSource.ts';
window.checkMap = async () => {
  console.log('Map fixture: starting GeoJSON render');
  window.attributionExecuted = false;
  const data = {type:'FeatureCollection',features:[{type:'Feature',properties:{selectedPattern:true},geometry:{type:'LineString',coordinates:[[-0.001,0],[0.001,0]]}}]};
  const map = new Map({container:'map',center:[0,0],zoom:16,attributionControl:false,
    style:{version:8,sources:{fixture:{type:'geojson',data,
      attribution:'<a href="https://example.org/fixture" onclick="window.attributionExecuted = true" onfocus="window.attributionExecuted = true">Fixture</a><details open onload="void 0" ontoggle="window.attributionExecuted = true">Unsafe</details>'}},
      layers:[{id:'fixture',source:'fixture',type:'line',paint:{'line-width':8,'line-color':'#007f76'}}]}});
  map.addControl(new AttributionControl({compact:false}));
  const waitForRender = () => new Promise((resolve,reject) => {
    const timer=setTimeout(()=>reject(Error('Map did not render')),30000);
    map.once('idle',()=>{clearTimeout(timer);resolve();});
  });
  await waitForRender();
  console.log('Map fixture: initial GeoJSON rendered');
  if (!map.queryRenderedFeatures({layers:['fixture']}).length) throw Error('GeoJSON worker did not render the fixture');
  map.addSource('vigo-service-vehicles',{type:'geojson',data:{type:'FeatureCollection',features:[
    {type:'Feature',properties:{hasBearing:true,bearing:90,mode:'bus',selectedRoute:false,routeColor:'#ffc72c',luminance:0.63},geometry:{type:'Point',coordinates:[0,0]}},
    {type:'Feature',properties:{hasBearing:false,bearing:0,mode:'rail',selectedRoute:false,routeColor:'#0a0a0a',luminance:0.003},geometry:{type:'Point',coordinates:[0,0.0005]}},
    {type:'Feature',properties:{pair:true,gapSeverity:'warning'},geometry:{type:'LineString',coordinates:[[0,0],[0,0.0005]]}}
  ]}});
  map.on('styleimagemissing', event => { throw Error('Vehicle glyph missing: ' + event.id) });
  setVehicleGround(map,'#0a111d');
  ensureVehicleMarkers(map);
  await waitForRender();
  console.log('Map fixture: vehicle markers rendered');
  if (map.queryRenderedFeatures({layers:['vigo-vehicle-headings']}).length !== 1) throw Error('Network vehicles need a heading only when the bearing is known');
  if (map.queryRenderedFeatures({layers:['vigo-vehicle-fronts']}).length !== 1) throw Error('A vehicle without a heading needs its front view');
  if (map.queryRenderedFeatures({layers:['vigo-vehicles']}).length !== 2) throw Error('Every vehicle, and no line between vehicles, needs a disc');
  const edge = () => JSON.stringify(map.getPaintProperty('vigo-vehicles','circle-stroke-color'));
  if (!edge().includes('#d5dde6')) throw Error('A dark map needs a light edge around dark route colors');
  setVehicleGround(map,'#eceef1');
  if (!edge().includes('#02060a')) throw Error('A light map needs a dark edge around light route colors');
  map.jumpTo({zoom:10});
  await waitForRender();
  if (map.queryRenderedFeatures({layers:['vigo-vehicle-headings','vigo-vehicle-fronts']}).length) throw Error('Zoomed out, vehicles are plain dots');
  map.jumpTo({zoom:16});
  map.setBearing(90);
  await waitForRender();
  console.log('Map fixture: map rotation rendered');
  if (map.getLayoutProperty('vigo-vehicle-headings','icon-rotation-alignment') !== 'map') throw Error('Vehicle compass bearings must rotate with the map');
  const next = waitForRender();
  setMapSourceData(map.getSource('fixture'), {...data,features:[{...data.features[0],geometry:{type:'LineString',coordinates:[[0,-0.001],[0,0.001]]}}]});
  await next;
  if (!map.queryRenderedFeatures({layers:['fixture']}).length) throw Error('GeoJSON source update did not render');
  console.log('Map fixture: source update rendered');
  const source = map.getSource('fixture');
  setStreetMapSourceData(source, data);
  setStreetMapSourceData(source, {...data, features:[]});
  const deadline = Date.now()+10000;
  while((await source.getData()).features.length) {
    if(Date.now()>deadline) throw Error('Cleared street data reappeared');
    await new Promise(resolve=>setTimeout(resolve,20));
  }
  await new Promise(resolve=>setTimeout(resolve,100));
  if((await source.getData()).features.length) throw Error('Superseded street data reappeared');
  // MapLibre keeps allow-listed attribution markup without event handlers and
  // drops any other element with its content.
  const attribution = document.querySelector('.maplibregl-ctrl-attrib');
  const link = attribution?.querySelector('a[href="https://example.org/fixture"]');
  if (!link || link.textContent !== 'Fixture') throw Error('Safe attribution markup did not render');
  if (link.getAttributeNames().some(name => name.startsWith('on'))) throw Error('Attribution event handlers survived sanitization');
  if (attribution.querySelector('details') || attribution.textContent.includes('Unsafe')) throw Error('Disallowed attribution markup survived sanitization');
  await new Promise(resolve=>setTimeout(resolve,50));
  if (window.attributionExecuted) throw Error('Attribution markup executed script');
  map.removeLayer('fixture'); map.removeSource('fixture');
  for (const id of ['vigo-vehicle-headings','vigo-vehicle-fronts','vigo-vehicles']) map.removeLayer(id); map.removeSource('vigo-service-vehicles');
  map.addLayer({id:'vigo-offline-bg',type:'background',paint:{'background-color':baseCanvasColor('offline','light')}});
  map.setBearing(0);
  map.jumpTo({center:[0,0],zoom:14.3});
  const localErrors=[]; map.on('error', event=>localErrors.push(event.error.message));
  installLocalBasemap(map,'fixture','r1');
  ensureLocalBasemapLayers(map,'light');
  await waitForRender();
  if (!map.queryRenderedFeatures({layers:['vigo-local-roads']}).length) throw Error('Local major roads did not render from vector tiles');
  if (!map.queryRenderedFeatures({layers:['vigo-local-water']}).length) throw Error('Local water did not render from vector tiles');
  if (!map.queryRenderedFeatures({layers:['vigo-local-rivers']}).length) throw Error('Local rivers did not render from vector tiles');
  if (localErrors.length) throw Error(localErrors.join('; '));
  for(let round=0;round<3;round++) {
    // Another City's tiles replace this source without leaking geometry.
    installLocalBasemap(map,'empty-city','r1');
    await waitForRender();
    if(map.queryRenderedFeatures({layers:['vigo-local-roads','vigo-local-water']}).length) throw Error('Previous City geometry reappeared after source replacement');
    removeLocalBasemap(map);
    installLocalBasemap(map,'fixture','r'+(round+2));
    ensureLocalBasemapLayers(map,'light');
    await waitForRender();
    if(!map.queryRenderedFeatures({layers:['vigo-local-roads','vigo-local-water']}).length) throw Error('Reinstalled City tiles did not render');
  }
  if(localErrors.length) throw Error(localErrors.join('; '));
  console.log('Map fixture: Rust vector tiles rendered and City replacement drew only the latest City');
  // The transit network: Rust tiles feed twins of the Studio's GeoJSON layers.
  ensureLayers(map);
  const journeyLayers={routes:false,segments:false,stops:false,transfers:false,coverage:false,scenario:false,access:false};
  const bikeFeatures=routingLineFeatures({legs:[{type:'bike',travelMode:'bike',durationMinutes:2,coordinates:[[-0.001,0],[0.001,0]]}]});
  setMapSourceData(map.getSource('vigo-routing'),bikeFeatures);
  applyLayerVisibility(map,journeyLayers,{routingVisible:true});
  await waitForRender();
  if(!map.getLayer('vigo-routing-bike') || !map.queryRenderedFeatures({layers:['vigo-routing-bike']}).length) throw Error('Calculated bicycle journey did not render');
  applyLayerVisibility(map,journeyLayers,{routingVisible:false});
  await waitForRender();
  if(map.queryRenderedFeatures({layers:['vigo-routing-bike','vigo-routing-bike-casing']}).length) throw Error('Bicycle journey remained visible outside the routing workspace');
  setMapSourceData(map.getSource('vigo-routing'),{type:'FeatureCollection',features:[]});
  installNetworkTiles(map,'fixture',{scope:'__bundle__',revision:'n1'});
  const networkLayers={routes:true,segments:false,stops:true,transfers:true,coverage:false,scenario:false,access:false};
  applyLayerVisibility(map,networkLayers,{networkTiles:'network'});
  map.setFilter(networkTileLayerId('vigo-selected-stop'),['==',['get','stopId'],'network::east']);
  await waitForRender();
  const tiledRoutes=new Set(map.queryRenderedFeatures({layers:[networkTileLayerId('vigo-routes')]}).map(feature=>feature.properties.featureId));
  if(!tiledRoutes.has('network::rail')||!tiledRoutes.has('network::bus')) throw Error('Network tiles did not draw both routes: '+[...tiledRoutes]);
  if(map.queryRenderedFeatures({layers:[networkTileLayerId('vigo-network-stops')]}).length<2) throw Error('Network tile stops did not render');
  if(map.queryRenderedFeatures({layers:[networkTileLayerId('vigo-selected-stop')]}).length!==1) throw Error('The selected stop filter must isolate one tile stop');
  // Route and Analyze draw only fixed-guideway context under their results.
  applyLayerVisibility(map,{...networkLayers,routes:false,stops:false,transfers:false},{networkTiles:'off',contextVisible:true});
  map.setFilter(contextRouteLayerId,contextRouteFilter([{routeType:1},{routeType:3}]));
  await waitForRender();
  const context=new Set(map.queryRenderedFeatures({layers:[contextRouteLayerId]}).map(feature=>feature.properties.featureId));
  if(context.size!==1||!context.has('network::rail')) throw Error('Context must show rail only: '+[...context]);
  if(map.queryRenderedFeatures({layers:[networkTileLayerId('vigo-routes')]}).length) throw Error('Hidden network tiles still answer queries');
  if(localErrors.length) throw Error(localErrors.join('; '));
  removeNetworkTiles(map);
  if(map.getSource('vigo-network')||map.getLayer(contextRouteLayerId)||map.getLayer(networkTileLayerId('vigo-routes'))) throw Error('Network tile resources leaked after removal');
  console.log('Map fixture: Rust network tiles drew routes, stops, selection and context');
  window.localPreviewMap=map;
  window.localPreviewDark=async()=>{syncBasemap(map,'offline','dark');await waitForRender();};
  window.localPreviewDispose=()=>{
    removeLocalBasemap(map);
    if(map.getSource('vigo-local-basemap') || map.getLayer('vigo-local-water')) throw Error('Local basemap resources leaked after removal');
    map.remove();document.getElementById('map').remove();
  };
  return {rendered:true,sourceUpdate:true,sanitizedAttribution:true,offlineDirections:true,networkHeadings:true,mapRotation:true,offlineBasemap:true,vectorTiles:true,latestCityGeometry:true,networkTiles:true};
};
`)
  await build({ configFile: false, root: temporary, cacheDir: path.join(temporary, 'vite-cache'), plugins: [react()], publicDir: false, logLevel: 'warn', build: { chunkSizeWarningLimit: 1500 } })
  // Vite empties dist; publish the tiles beside the built Studio afterwards.
  const tileDirectory = (city) => path.join(temporary, 'dist', 'api', 'projects', city, 'basemap-tiles')
  let renderedTiles = 0
  for (let z = 0; z <= 16; z += 1) {
    const scale = 2 ** z, column = (lon) => Math.floor((lon + 180) / 360 * scale)
    const row = (lat) => Math.floor((1 - Math.log(Math.tan(lat * Math.PI / 180) + 1 / Math.cos(lat * Math.PI / 180)) / Math.PI) / 2 * scale)
    for (let x = column(-0.03); x <= column(0.03); x += 1) for (let y = row(0.03); y <= row(-0.03); y += 1) {
      const tile = await renderNativeLocalBasemapTile(storePath, z, x, y)
      if (tile.length) renderedTiles += 1
      for (const [city, bytes] of [['fixture', tile], ['empty-city', Buffer.alloc(0)]]) {
        await fs.mkdir(path.join(tileDirectory(city), String(z), String(x)), { recursive: true })
        await fs.writeFile(path.join(tileDirectory(city), String(z), String(x), `${y}.mvt`), bytes)
      }
    }
  }
  assert(renderedTiles > 0, 'The fixture store must produce tiles')
  // A rail line and a bus line through the fixture viewport, served as the
  // Studio requests them: /api/projects/{City}/network-tiles/z/x/y.mvt.
  await registerNativeTransitNetwork(networkKey, JSON.stringify(transitNetworkInput({ feeds: [{ id: 'network', name: 'Fixture', mapPreview: {
    routes: [
      { id: 'rail', shortName: 'R', longName: 'Rail', color: '#da291c', routeType: 1, tripCount: 200, geometrySource: 'shape', coordinates: [[-0.004, 0.0015], [0.004, 0.0015]], stopIds: [] },
      { id: 'bus', shortName: 'B', longName: 'Bus', color: '#ffc72c', routeType: 3, tripCount: 80, geometrySource: 'shape', coordinates: [[-0.004, -0.0015], [0.004, -0.0015]], stopIds: [] },
    ],
    stops: [
      { id: 'west', name: 'West', lon: -0.003, lat: 0.0015, routes: ['rail'], tripCount: 200, transferScore: 10 },
      { id: 'east', name: 'East', lon: 0.003, lat: 0.0015, routes: ['rail', 'bus'], tripCount: 280, transferScore: 90 },
    ],
  } }] }, bundleNetworkScope)))
  let networkTiles = 0
  for (let z = 0; z <= 15; z += 1) {
    const scale = 2 ** z, column = (lon) => Math.floor((lon + 180) / 360 * scale)
    const row = (lat) => Math.floor((1 - Math.log(Math.tan(lat * Math.PI / 180) + 1 / Math.cos(lat * Math.PI / 180)) / Math.PI) / 2 * scale)
    for (let x = column(-0.03); x <= column(0.03); x += 1) for (let y = row(0.03); y <= row(-0.03); y += 1) {
      const tile = await renderNativeTransitNetworkTile(networkKey, z, x, y)
      if (tile.length) networkTiles += 1
      const directory = path.join(temporary, 'dist', 'api', 'projects', 'fixture', 'network-tiles', String(z), String(x))
      await fs.mkdir(directory, { recursive: true })
      await fs.writeFile(path.join(directory, `${y}.mvt`), tile)
    }
  }
  assert(networkTiles > 0, 'The fixture network must produce tiles')
  const dist = path.join(temporary, 'dist')
  await fs.writeFile(path.join(temporary, 'main.cjs'), `
const {app,BrowserWindow,protocol,net} = require('electron');
const path = require('node:path');
const fs = require('node:fs/promises');
const {pathToFileURL} = require('node:url');
app.setPath('userData', ${JSON.stringify(path.join(temporary, 'profile'))});
protocol.registerSchemesAsPrivileged([{scheme:'vigo',privileges:{standard:true,secure:true,supportFetchAPI:true,corsEnabled:true}}]);
app.whenReady().then(async()=>{
 try {
  protocol.handle('vigo', request=>new URL(request.url).pathname.startsWith('/pending-basemap/') ? new Promise(()=>{}) : net.fetch(pathToFileURL(path.join(${JSON.stringify(dist)},new URL(request.url).pathname === '/' ? 'index.html' : decodeURIComponent(new URL(request.url).pathname))).href));
  const window=new BrowserWindow({show:true,webPreferences:{backgroundThrottling:false,sandbox:true,contextIsolation:true,nodeIntegration:false}});
  const externalRequests=[];
  window.webContents.session.webRequest.onBeforeRequest({urls:['http://*/*','https://*/*']},(details,callback)=>{externalRequests.push(details.url);callback({cancel:true})});
  window.webContents.on('console-message', event => console.log(event.message));
  await window.loadURL('vigo://studio/');
  console.log('Map fixture: Studio protocol loaded');
  console.log(JSON.stringify(await window.webContents.executeJavaScript('window.checkMap()')));
  const previewDirectory=${JSON.stringify(process.env.VIGO_BASEMAP_SCREENSHOT_DIR ?? '')};
  if(previewDirectory) {await fs.mkdir(previewDirectory,{recursive:true});await fs.writeFile(path.join(previewDirectory,'local-map-light.png'),(await window.webContents.capturePage({x:8,y:8,width:512,height:512})).toPNG());}
  await window.webContents.executeJavaScript('window.localPreviewDark()');
  if(previewDirectory) await fs.writeFile(path.join(previewDirectory,'local-map-dark.png'),(await window.webContents.capturePage({x:8,y:8,width:512,height:512})).toPNG());
  await window.webContents.executeJavaScript('window.localPreviewDispose()');
  console.log(JSON.stringify(await window.webContents.executeJavaScript('window.checkCityFirstRender()')));
  console.log(JSON.stringify(await window.webContents.executeJavaScript('window.checkCityFirstRender(true)')));
  if(externalRequests.length) throw Error('Offline map fixture attempted external requests: '+externalRequests.join(', '));
  app.exit(0);
 } catch(error) {console.error(error);app.exit(1);}
});`)
  const ciFlags = process.platform === 'linux' && process.env.CI ? ['--no-sandbox'] : []
  // Apple Silicon runners expose Metal. Windows and Linux CI
  // runners use the bundled CPU renderer for this trusted, offline fixture.
  const nativeGraphics = process.platform === 'darwin' && process.arch === 'arm64'
    && process.env.VIGO_TEST_SOFTWARE_RENDERING !== '1'
  const graphicsFlags = nativeGraphics ? [] : ['--use-gl=angle', '--use-angle=swiftshader', '--enable-unsafe-swiftshader']
  if (process.platform === 'darwin' && !nativeGraphics) {
    // Electron ships the CPU driver, but macOS ANGLE looks for the Vulkan
    // loader filename. Use that same bundled driver under the expected name
    // only during this offline test; the shipped application is unchanged.
    const libraries = path.resolve(path.dirname(electronPath), '../Frameworks/Electron Framework.framework/Versions/A/Libraries')
    const alias = path.join(libraries, 'libvulkan.dylib')
    try {
      await fs.link(path.join(libraries, 'libvk_swiftshader.dylib'), alias)
      softwareLoader = alias
    } catch (error) {
      if (error.code !== 'EEXIST') throw error
    }
  }
  // An empty value still enables Node mode on Windows; remove the variable.
  const env = { ...process.env }
  delete env.ELECTRON_RUN_AS_NODE
  const child = spawn(electronPath, [...ciFlags, ...graphicsFlags, path.join(temporary, 'main.cjs')], {
    stdio: 'inherit', env,
  })
  // Each rendering assertion has its own bounded wait. Allow the complete
  // sequence of fresh software-rendered maps to finish on shared CI hardware.
  const timeout = setTimeout(() => child.kill(), 180_000)
  try {
    const code = await new Promise((resolve, reject) => { child.on('error', reject); child.on('exit', resolve) })
    assert.equal(code, 0, 'Built map must render through the Studio protocol and sanitize attribution')
  } finally { clearTimeout(timeout) }
} finally {
  disposeNativeRoutingKernel(storePath)
  releaseNativeTransitNetwork(networkKey)
  if (softwareLoader) await fs.unlink(softwareLoader)
  await fs.rm(temporary, { recursive: true, force: true, maxRetries: 20, retryDelay: 50 })
}

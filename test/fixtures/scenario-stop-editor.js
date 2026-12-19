import React, { useLayoutEffect } from 'react';
import { createRoot } from 'react-dom/client';
import { flushSync } from 'react-dom';
import { ScenarioPanel } from '/src/components/scenarios/ScenarioPanel.tsx';
import { ScenarioChangeEditor } from '/src/components/scenarios/ScenarioChangeEditor.tsx';
import { useScenarioLibrary } from '/src/app/useScenarioLibrary.ts';
import { applyScenarioStopNames } from '/src/app/useScenarioStopNames.ts';
import { scenarios } from '/src/state/scenarios.ts';
import { city } from '/src/state/city.ts';
import { shell } from '/src/state/shell.ts';
import { scenarioPointFromMap, moveScenarioStopFromMap } from '/src/state/scenarioEditor.ts';
import { buildRoutingPointFromMap } from '/src/routingUi.ts';
import '/src/index.css';
import '/src/App.css';
const feeds = ['Bus', 'Rail'].map(name => ({
  id:name, name, warnings:[], issues:[], tables:[], summary:{routes:0,stops:0}, routingStore:{status:'ready'},
}));
const project = {id:'fixture',name:'Boston',feeds,summary:{feeds:feeds.length,routes:0,stops:0},jobs:[],artifacts:[]};
city.set({projects:[project],selectedProjectId:project.id});
shell.set({activeRouteTool:'scenarios'});
let library, requests = 0, assembly = false;
window.fetch = async (url, options = {}) => {
  if (String(url).includes('/vtfs-timetable?')) return new Response(null, {status:404});
  if (String(url).endsWith('/vtfs-return') && options.body === '{}') return Response.json({
    group:{id:'baseline',name:'Baseline',feedIds:feeds.map(feed=>feed.id)},
    scenario:{id:'returned',name:'Returned edits',interventions:[]},
  });
  if (String(url).includes('/place?')) {
    requests++;
    const points = new URL(String(url), location.origin).searchParams.get('points').split(';');
    return Response.json({places:points.map((point, index) => ({label:Number(point.split(',')[0]) === -71.2 ? 'Moved street' : ['Cambridge Street near Ames Street','Washington Street near School Street','Beacon Street'][index % 3]}))});
  }
  return Response.json({library:null,revision:options.method === 'PUT' ? 1 : 0});
};
const stop = (id, lon) => ({id,label:'42.3500, ' + lon,coordinate:[lon,42.35],source:'map',editStatus:'added'});
const line = {id:'line',name:'Clarkson Line',kind:'add-line',geometryMode:'straight-line',stops:[stop('a',-71.08),stop('b',-71.09)],headwayMinutes:10,averageSpeedKph:25,startMinutes:300,endMinutes:1500,bidirectional:true};
// Each layout has its own document. A hidden Electron window can measure
// the previous width when a resize and a React update happen in one frame.
const panelWidth = new URLSearchParams(location.search).has('narrow') ? 250 : 350;
function App() {
  library = useScenarioLibrary(project);
  useLayoutEffect(() => scenarios.set({projectId:project.id,library}));
  const change = library.scenarioDrafts[0]?.interventions[0];
  return React.createElement('div',{className:'app-shell appearance-light',style:{height:'100vh'}},
    React.createElement('div',{className:'sidebar-panel',style:{width:panelWidth,flexShrink:0,height:'100vh',overflow:'auto',padding:'12px'}},
      assembly ? React.createElement(ScenarioPanel) : React.createElement(React.Fragment,null,React.createElement('h2',null,'Scenarios'), change ? React.createElement(ScenarioChangeEditor,{change}) : null)));
}
createRoot(document.getElementById('root')).render(React.createElement(App));
const check = (condition, message) => {if(!condition) throw Error(message)};
const until = async (fn) => {for(let n=0;n<200;n++){if(fn()) return;await new Promise(resolve=>setTimeout(resolve,25));}throw Error('Timed out');};
window.runTests = async () => {try {
  await until(()=>library?.saveState === 'saved');
  flushSync(()=>library.setScenarioDrafts([{id:'case-a',name:'HarisNet',groupId:'baseline',interventions:[line]}]));
  await until(()=>document.body.textContent.includes('Cambridge Street near Ames Street'));
  check(requests > 0,'Did not reuse place-name service');
  const getStops = () => library.scenarioDrafts[0].interventions[0].stops;
  const insert = document.querySelector('[aria-label="Insert stop between 1 and 2"]');
  check(insert,'New lines lack a middle insertion control');
  flushSync(()=>insert.click());
  flushSync(()=>scenarioPointFromMap(buildRoutingPointFromMap([-71.085,42.35],'42.35, -71.085')));
  check(getStops().length===3 && getStops()[0].id==='a' && getStops()[2].id==='b','Middle insertion reordered or replaced existing stops');
  check(getStops()[1].editStatus==='inserted','Inserted stop lost provenance');
  flushSync(()=>moveScenarioStopFromMap(0,[-71.2,42.35]));
  check(getStops()[0].label.includes('-71.2000'),'Dragging retained the old address');
  await until(()=>getStops()[0].label==='Moved street');
  const drafts=library.scenarioDrafts;
  check(applyScenarioStopNames(drafts,'line',[{id:'a',coordinate:[-71.08,42.35],label:'Stale address'}])===drafts,'Late lookup renamed a moved stop');
  check(document.querySelector('.scenario-stop-list').getBoundingClientRect().height < 160, 'Insertion controls added permanent rows');
  check(getComputedStyle(document.querySelector('.scenario-stop-insert')).opacity === '0', 'Insertion control visible at rest');
  const action=document.querySelector('.scenario-stop-action:not(:disabled)');
  check(getComputedStyle(action).opacity==='0','Stop actions visible at rest');
  action.focus();
  check(getComputedStyle(action).opacity==='1','Keyboard focus did not reveal stop actions');
  action.blur();
  for(const control of document.querySelectorAll('.reach-number-input')) {
    const input=control.querySelector('input').getBoundingClientRect(), unit=control.querySelector('span').getBoundingClientRect();
    check(unit.left-input.right>=5,'Numeric value overlaps unit');
  }
  const rows=[...document.querySelectorAll('.scenario-stop-list > li')];
  check(rows.every(row=>Math.abs(row.getBoundingClientRect().height-32)<0.1),'Stop rows have inconsistent heights');
  check(!document.querySelector('.scenario-stop-index') && !document.querySelector('.scenario-stop-name small'),'Number or edit-status labels remain');
  const originalOrder=getStops().map(stop=>stop.id);
  flushSync(()=>document.querySelector('[title="Move later"]').click());
  check(getStops()[1].id===originalOrder[0] && getStops()[0].id===originalOrder[1],'Move later did not reorder stops');
  const fields=[...document.querySelectorAll('.scenario-service .reach-number-field')];
  check(fields[0].getBoundingClientRect().top===fields[1].getBoundingClientRect().top,'Service controls did not share a compact row');
  check(document.querySelector('.sidebar-panel').scrollWidth<=350,'Panel overflows');
  return {middleInsertion:true,localNames:true,movedStopSafety:true,keyboardActions:true,unitSpacing:true};
} catch(error) {return {failed:error.stack}}};

window.runAssemblyTests = async (width = panelWidth) => {try {
  await until(()=>library?.saveState === 'saved');
  assembly = true;
  flushSync(()=>library.setScenarioDrafts([
    {id:'case-a',name:'HarisNet',groupId:'baseline',interventions:[line]},
    {id:'case-b',name:'Frequent network',groupId:'baseline',interventions:[line]},
  ]));
  await until(()=>document.querySelector('.scenario-change-library'));
  flushSync(()=>document.querySelector('.scenario-change-library > summary').click());
  const toggle = () => document.querySelector('.scenario-library-row input');
  check(toggle().checked,'Active membership not shown');
  check(document.body.textContent.includes('Shared by 2 scenarios'),'Shared edit scope is invisible');
  flushSync(()=>toggle().click());
  check(!library.scenarioDrafts[0].interventions.length && library.scenarioDrafts[1].interventions.length === 1,'Removing membership changed another scenario');
  check(library.reusableChanges.some(change=>change.id==='line'),'Removing membership deleted the reusable definition');
  flushSync(()=>toggle().click());
  check(library.scenarioDrafts[0].interventions[0].id==='line','Reassembly copied the definition');
  check(document.querySelector('.scenario-library-delete').disabled,'Used definition can be deleted accidentally');
  const handoff = document.querySelector('section[aria-label="Timetables"] .scenario-handoff');
  check(!handoff.open, 'VTFS actions should start collapsed');
  handoff.querySelector('summary').click();
  const buttons = handoff.querySelectorAll('.kit-button');
  const panel = document.querySelector('.sidebar-panel');
  await document.fonts.ready;
  await new Promise(requestAnimationFrame);
  check(panelWidth === width && panel.offsetWidth === width, 'Expected a ' + width + 'px panel, got ' + panel.offsetWidth + ' (' + panel.style.width + ')');
  for (const row of [handoff, document.querySelector('.scenario-switcher-row')]) {
    check(row.clientWidth > 0 && row.scrollWidth <= row.clientWidth && row.clientWidth <= width,
      row.className + ' at ' + width + 'px: ' + JSON.stringify({content: row.scrollWidth, available: row.clientWidth}));
  }
  const [send, save] = Array.from(buttons, button => button.getBoundingClientRect());
  const stacked = send.bottom <= save.top && send.left === save.left;
  const adjacent = send.top === save.top && send.right <= save.left;
  check(send.height >= 32 && save.height >= 32 && (width === 250 ? stacked : adjacent),
    'VTFS actions at ' + width + 'px: ' + JSON.stringify({send, save, available: handoff.clientWidth}));
  buttons[1].click();
  const zip = () => handoff.querySelector('input[accept=".zip"]');
  await until(zip);
  check(zip().hidden && buttons[0].disabled && buttons[1].disabled, 'Missing source did not request the original archive');
  const choose = (input, file) => {
    const data = new DataTransfer();
    data.items.add(file);
    input.files = data.files;
    flushSync(() => input.dispatchEvent(new Event('change', {bubbles:true})));
    check(!input.value, 'Choosing the same file again would not trigger a change');
  };
  choose(zip(), new File(['sample'], 'original.zip'));
  check(!buttons[1].disabled && handoff.textContent.includes('original.zip'), 'Selected source was not shown');
  const select = handoff.querySelector('select');
  select.selectedIndex = 1;
  flushSync(() => select.dispatchEvent(new Event('change', {bubbles:true})));
  await until(() => !zip());
  check(!handoff.textContent.includes('original.zip'), 'Stale ZIP carried over to another timetable');
  const original = JSON.stringify(library.scenarioDrafts);
  choose(handoff.querySelector('input[accept=".json"]'), new File(['{}'], 'edits.json'));
  await until(() => library.activeScenarioId === 'returned');
  check(JSON.stringify(library.scenarioDrafts.slice(0,2)) === original, 'Import changed the original scenarios');
  return {compositionControls:true,sharedScope:true,vtfsCopy:true,compactActions:true};
} catch(error) {return {failed:error.stack}}};

const runButton = document.createElement('button'); runButton.textContent = 'Load test scenario'; runButton.onclick = () => (location.search.includes('assembly') ? window.runAssemblyTests() : window.runTests()).then(result => { runButton.textContent = JSON.stringify(result); }); document.body.append(runButton);

window.checkTimetableEditor = async () => {
  const button = label => [...document.querySelectorAll('button')].find(node => node.textContent === label);
  flushSync(() => button('Add timetable rows').click());
  flushSync(() => button('Sat').click());
  flushSync(() => button('Sun').click());
  const first = document.querySelector('.scenario-timetable-row');
  const until = first.querySelectorAll('select')[1];
  until.value = '540';
  flushSync(() => until.dispatchEvent(new Event('change', { bubbles: true })));
  flushSync(() => first.querySelector('input[type="checkbox"]').click());
  flushSync(() => button('Copy row').click());
  const rows = library.scenarioDrafts[0].interventions[0].timetables;
  check(rows.length === 2 && rows[0].id !== rows[1].id, 'Copied row needs its own identity');
  check(rows.every(row => row.endMinutes === 540 && row.exactTimes === true && String(row.daysOfWeek) === '1,2,3,4,5'), 'Copied timetable lost hours, weekdays or exact schedule');
  for (const row of document.querySelectorAll('.scenario-timetable-row')) check(row.clientWidth >= 250 && row.scrollWidth <= row.clientWidth + 1, 'Timetable row must use the full panel width without overflow');
  return { distinctRows: true, peakPeriodEnd: true, weekdays: true, exactSchedules: true, fitsPanel: true };
};

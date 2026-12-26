#!/usr/bin/env node
'use strict';
// Run with node contrib/test-dashboard-fleet.cjs. Use the actual Dashboard
// functions and synthetic responses. Nothing reaches a station or Core.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const src = fs.readFileSync(path.join(__dirname, '../crates/tetra-entities/src/net_dashboard/html.rs'), 'utf8');

function extract(start, end) {
  const i = src.indexOf(start);
  const j = src.indexOf(end, i + start.length);
  assert.ok(i >= 0 && j > i, 'Missing Dashboard function — ' + start);
  return src.slice(i, j);
}
const dashboard = [
  extract('function vcSet(id,v)', 'function syncVcTimerReset('),
  extract('function vcPresenceSecs(v)', 'function syncAllVcTimerResets('),
  extract('async function loadRoaming()', 'function roamRenderBrew()'),
  extract('let fleetState=null;', 'function renderMaintBanner()'),
  extract('function renderFleetBadge()', 'setInterval(refreshFleetControl,'),
  extract('function roamReregBody()', '// What the primary network'),
  extract('function roamTelemetryMode()', "['rm-rxlev','rm-fast-th'"),
].join('\n');

async function exercise(reload) {
  const requests = [];
  const confirms = [];
  let rejectSettings = false;
  const messages = new Map();
  const elements = new Map();
  function element(id) {
    if (!elements.has(id)) {
      const classes = new Set();
      elements.set(id, {
        type: id === 'rm-cmd-on' ? 'checkbox' : 'text',
        get value() { return this.text || ''; },
        set value(v) { this.text = String(v); },
        classList: { add: c => classes.add(c), remove: c => classes.delete(c), contains: c => classes.has(c) },
        style: {}, querySelector: () => ({}), replaceChildren() {}, append() {}, focus() {},
      });
    }
    return elements.get(id);
  }
  // What the Brew server told this login: where the control link connects (or why not).
  const core = {host: 'core.example.test', port: 443, available: true, url: 'wss://ctl.example.test:9001/'};
  let active = false, fault = {}, told = 'address', telemetry = null;
  const fleet = () => ({
    enabled: active, connected: active, control_offered: active, ...fault, command: active ? 'on' : 'missing',
    automatic_target: core, offered: true, suspended: false, brew_login: '1000001',
    links: {
      possible: true, login: '1000001',
      control: {selected: active, state: told, url: told === 'address' || told === 'refused' ? core.url : null, connected: active},
      telemetry: {selected: false, state: 'address', url: 'wss://tel.example.test:9002/', connected: false},
    },
  });
  const reply = data => ({ok: true, status: 200, json: async () => data, text: async () => JSON.stringify(data)});
  async function fetch(url, opts) {
    const body = opts.body ? JSON.parse(opts.body) : null;
    const route = (opts.method || 'GET') + ' ' + url;
    requests.push({route, body});
    switch (route) {
      case 'GET /api/roaming':
        return reply({
          command: active ? {enabled: true, automatic: true} : null, fleet_control: fleet(),
          cells: [{id: 0, primary: true, neighbours: [], location_area: 2}],
          networks: [{name: 'home', mode: 'core'}], telemetry, presence_check_secs: 0,
          reselect: {fast_threshold_db: 6, slow_threshold_db: 4, fast_hysteresis_db: 4, slow_hysteresis_db: 2},
        });
      case 'POST /api/fleet-control':
        if (!body.command) return reply({ok: false, need_command: true});
        active = true;
        return reply({ok: true, enabled: true, restart: true});
      case 'GET /api/fleet-control': return reply(fleet());
      case 'POST /api/roaming':
        return rejectSettings ? {ok: false, status: 400, text: async () => 'Invalid threshold'} : reply({ok: true});
      default: throw new Error('Unexpected request ' + route);
    }
  }
  const skip = () => {};
  const ctx = vm.createContext({
    fetch, t: k => k, escHtml: v => v, setText: (key, value) => messages.set(key, value), roamInitSelects: skip, roamMnShow: skip,
    roamRenderBrew: skip, roamRenderNetworks: skip, roamCloseEditor: skip,
    roamRenderNeighbours: skip, roamDbmHint: skip, installCfgHelp: skip,
    renderMaintBanner: skip,
    roamRenderCells: () => { element('rm-la-0').value = ctx.roamData.cells[0].location_area; },
    document: {
      getElementById: element, querySelector: () => ({}), querySelectorAll: () => [], createTextNode: x => x, createElement: () => ({}),
    },
    confirm: text => { confirms.push(text); return true; },
    alert: text => { messages.set('alert', text); },
    openSvcConfirm: async () => { confirms.push('revoke management'); return true; },
  });
  vm.runInContext(dashboard, ctx, {timeout: 1000});
  await ctx.loadRoaming();
  assert.match(ctx.fleetRow(), /rm-fleet-on/);
  assert.equal(element('rm-cmd-on').checked, false);
  assert.equal(element('rm-cmd-mode').value, 'auto');
  await ctx.fleetToggle(true);
  assert.ok(element('fleet-cmd-modal').classList.contains('open'));
  assert.equal(element('fc-mode').value, 'auto');
  element('rm-tel-host').value = 'unsaved.example.test';
  await ctx.fleetCmdSave();
  assert.equal(element('rm-tel-host').value, 'unsaved.example.test', 'Unrelated drafts must survive');
  assert.equal(element('rm-cmd-on').checked, true);
  assert.equal(ctx.roamData.command.enabled, true);
  assert.equal(ctx.roamData.command.automatic, true);
  assert.ok(!Object.hasOwn(ctx.roamData.command, 'password'));
  assert.deepEqual(requests[2].body, {enabled: true, command: {automatic: true}});
  await ctx.refreshFleetControl();
  assert.equal(ctx.roamData.fleet_control.connected, true);
  assert.equal(ctx.roamData.fleet_control.command, 'on');
  // A Brew offer by itself cannot make the control connection operational.
  for (const [failure, reason] of [
    [{connected: false, auth_failed: true}, 'fc_auth_failed'],
    [{connected: false}, 'fleet_not_connected'],
    [{control_offered: false}, 'fc_no_offer'],
    [{}, 'fleet_desc'],
  ]) {
    fault = failure;
    await ctx.refreshFleetControl();
    assert.ok(ctx.fleetRow().includes(reason));
    assert.equal(element('fleet-badge-label').textContent, reason === 'fleet_desc' ? 'fleet_on' : 'offline');
    assert.ok(ctx.fleetRow().includes(' checked'), 'Connection status must not revoke permission');
  }
  // An automatic channel says why it is down: the Brew server decides where it connects.
  for (const [state, reason] of [['denied', 'link_denied'], ['not_offered', 'link_not_offered'], ['refused', 'link_refused']]) {
    told = state;
    fault = {connected: false, control_offered: false, suspended: true, auth_failed: state === 'refused'};
    await ctx.refreshFleetControl();
    assert.ok(ctx.fleetRow().includes(reason), reason);
    assert.equal(element('fleet-badge-label').textContent, 'offline');
    assert.ok(ctx.fleetRow().includes(' checked'), 'Connection status must not revoke permission');
  }
  told = 'address';
  fault = {};
  await ctx.refreshFleetControl();
  if (reload) await ctx.loadRoaming();
  assert.equal(element('rm-cmd-on').checked, true);
  assert.equal(await ctx.roamSave(), true);
  assert.deepEqual(confirms, ['roam_confirm_save']);
  const last = requests.at(-1);
  assert.equal(last.route, 'POST /api/roaming');
  assert.ok(!Object.hasOwn(last.body, 'command'), 'A general save must preserve the new channel');

  // Revoking remote control is part of the validated Infrastructure save.
  // A 400 must never be preceded by a successful, separate switch-off.
  const before = requests.length;
  const box = element('rm-cmd-on');
  box.checked = false;
  await ctx.roamCmdToggle(box);
  assert.deepEqual(confirms.slice(-2), ['revoke management', 'revoke management']);
  rejectSettings = true;
  assert.equal(await ctx.roamSave(), false);
  assert.equal(messages.get('roam-msg'), 'Invalid threshold');
  assert.equal(ctx.roamData.command.enabled, true);
  assert.deepEqual(requests.slice(before).map(r => r.route), ['POST /api/roaming']);
  assert.deepEqual(requests.at(-1).body.command, {enabled: false, automatic: true});
  rejectSettings = false;
  assert.equal(await ctx.roamSave(), true);
  assert.equal(ctx.roamData.command.enabled, false);
  assert.deepEqual(requests.slice(before).map(r => r.route), ['POST /api/roaming', 'POST /api/roaming']);

  // Telemetry on Automatic: only the mode and what the station says about itself are sent,
  // never a receiver or a login (those come from the Brew server and the Brew login).
  assert.equal(element('rm-tel-mode').value, 'disabled');
  assert.ok(!Object.hasOwn(requests.at(-1).body, 'telemetry'), 'An unchanged Off is not sent');
  element('rm-tel-mode').value = 'auto';
  element('rm-tel-host').value = 'unsaved.example.test';
  element('rm-tel-site').value = ' Site ';
  ctx.roamTelemetryState();
  assert.equal(messages.get('rm-tel-state'), 'fc_auto · roam_link_down');
  assert.equal(await ctx.roamSave(), true);
  assert.deepEqual(requests.at(-1).body.telemetry, {enabled: true, automatic: true, site_name: 'Site', latitude: null, longitude: null});
  assert.equal(ctx.roamData.telemetry.automatic, true);
  // An unrelated save leaves the automatic link alone; a changed site name is sent.
  assert.equal(await ctx.roamSave(), true);
  assert.ok(!Object.hasOwn(requests.at(-1).body, 'telemetry'));
  element('rm-tel-site').value = 'Other';
  assert.equal(await ctx.roamSave(), true);
  assert.deepEqual(requests.at(-1).body.telemetry, {enabled: true, automatic: true, site_name: 'Other', latitude: null, longitude: null});
  // Half a position is refused before anything is sent.
  const sent = requests.length;
  element('rm-tel-lat').value = '48.2';
  assert.equal(await ctx.roamSave(), false);
  assert.equal(requests.length, sent);
  assert.equal(messages.get('alert'), 'roam_tel_need_pos');
  element('rm-tel-lat').value = '';
  // Off keeps the mode on file: only the switch is sent.
  element('rm-tel-mode').value = 'disabled';
  assert.equal(await ctx.roamSave(), true);
  assert.deepEqual(requests.at(-1).body.telemetry, {enabled: false});
  assert.equal(ctx.roamData.telemetry.automatic, true);
  // Manual sends the receiver as before.
  element('rm-tel-mode').value = 'manual';
  element('rm-tel-host').value = 'manual.example.test';
  element('rm-tel-port').value = '9443';
  assert.equal(await ctx.roamSave(), true);
  const manual = requests.at(-1).body.telemetry;
  assert.deepEqual([manual.enabled, manual.automatic, manual.host, manual.port], [true, false, 'manual.example.test', 9443]);
}

async function sdsSave(ok) {
  let reloaded = false, message;
  const ctx = vm.createContext({
    t: key => key, document: {getElementById: () => ({checked: true})},
    remoteIssis: [42], remoteCmds: [{status_code: 61000, action: 'ip'}],
    fetch: async url => {
      assert.equal(url, '/api/sds-commands');
      return {ok, status: ok ? 200 : 500, text: async () => ok ? 'OK' : 'Not writable'};
    },
    setRemoteMsg: (text, success) => { message = [text, success]; },
    loadSdsCommands: () => { reloaded = true; },
  });
  vm.runInContext(extract('async function saveSdsCommands()', 'function setRemoteMsg('), ctx);
  await ctx.saveSdsCommands();
  assert.equal(reloaded, ok);
  assert.deepEqual(message, ok ? ['settings_saved', true] : ['save_fail: Not writable', false]);
}

(async () => {
  await exercise(false);
  await exercise(true);
  await sdsSave(false);
  await sdsSave(true);
  console.log('Fleet activation, atomic Infrastructure save and SDS feedback checks passed.');
})().catch(error => { console.error(error); process.exitCode = 1; });

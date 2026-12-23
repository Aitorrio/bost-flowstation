#!/usr/bin/env node
'use strict';
// Run with node contrib/test-dashboard-setup-brew.cjs. The setup wizard's "Brew server: simple
// set-up" step, with the actual Dashboard functions and synthetic responses. Nothing reaches a
// station or a server; the clock is the test's own.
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
const step = extract('let wizBrewRun=0;', 'async function setupScanSdr(inWizard){');

const link = (state, connected, url) => ({selected: true, state, connected: !!connected, url: url || null});
const TEL = 'wss://brew.example.test:9001/', CTL = 'wss://brew.example.test:9002/';
// What the station reports while it connects: Brew, then both links.
const status = (brew_up, telemetry, control, more) => ({
  enabled: false, offered: true, connected: !!control.connected,
  links: {brew_up, possible: true, login: '2321001', telemetry, control}, ...more,
});
const UP = status(true, link('address', true, TEL), link('address', true, CTL));

// One run of the step. `polls` are the answers to GET /api/fleet-control in order (the last one
// repeats); a number is an HTTP status without a body. `form` overrides the entered values.
async function run({polls = [UP], form = {}, save = {ok: true}, saved = {brew: null, networks: false}, fleetAnswer = {ok: true, enabled: true}}) {
  const requests = [], messages = new Map(), elements = new Map();
  let clock = 0, poll = 0;
  function element(id) {
    if (!elements.has(id)) {
      const classes = new Set();
      elements.set(id, {
        value: '', checked: false, hidden: false, disabled: false, placeholder: '', textContent: '', children: [],
        classList: {toggle: (c, on) => (on ? classes.add(c) : classes.delete(c)), contains: c => classes.has(c)},
        replaceChildren(...rows) { this.children = rows; },
      });
    }
    return elements.get(id);
  }
  const entered = {host: 'brew.example.test', port: '443', user: '2321001', pass: 'secret', tls: true, auto: true, fleet: false, ...form};
  for (const [id, v] of Object.entries(entered)) {
    if (typeof v === 'boolean') element('wiz-brew-' + id).checked = v;
    else element('wiz-brew-' + id).value = v;
  }
  const reply = data => ({ok: true, status: 200, json: async () => data, text: async () => JSON.stringify(data)});
  async function fetch(url, opts = {}) {
    const route = (opts.method || 'GET') + ' ' + url;
    requests.push({route, body: opts.body ? JSON.parse(opts.body) : null});
    switch (route) {
      case 'GET /api/setup/brew': return reply(saved);
      case 'POST /api/setup/brew': return save.ok ? reply({}) : {ok: false, status: 400, text: async () => save.error};
      case 'GET /api/fleet-control': {
        const answer = polls[Math.min(poll++, polls.length - 1)];
        return typeof answer === 'number' ? {ok: false, status: answer} : reply(answer);
      }
      case 'POST /api/fleet-control': return reply(fleetAnswer);
      default: throw new Error('Unexpected request ' + route);
    }
  }
  const ctx = vm.createContext({
    fetch, t: k => k, wizStep: 4, wizNext: () => {}, refreshFleetControl: () => {},
    setText: (id, text) => messages.set(id, text),
    setTimeout: (fn, ms) => { clock += ms; fn(); },
    Date: {now: () => clock},
    document: {
      getElementById: element,
      createElement: () => ({className: '', textContent: '', parts: [], append(...parts) { this.parts = parts; }}),
    },
  });
  vm.runInContext(step, ctx, {timeout: 1000});
  await ctx.wizBrewLoad();
  const loaded = requests.length;
  await ctx.wizBrewConnect();
  // The result as the operator reads it: one line per connection, name and text, green or not.
  const lines = Object.fromEntries(element('wiz-brew-result').children.map(row => [row.parts[1].textContent, [row.parts[2].textContent, row.parts[0].className === 'on']]));
  return {
    requests: requests.slice(loaded), routes: requests.slice(loaded).map(r => r.route), lines, clock, element,
    message: messages.get('wiz-brew-msg'), done: element('wiz-brew-next').classList.contains('btn-primary'),
    fleetPosts: requests.filter(r => r.route === 'POST /api/fleet-control'),
  };
}

(async () => {
  // Nothing is sent while the form cannot work.
  for (const [form, why] of [
    [{host: ''}, 'wiz_brew_need'], [{host: 'two words'}, 'wiz_brew_need'], [{user: 'OE1XYZ'}, 'wiz_brew_need'],
    [{port: '70000'}, 'fc_bad_port'], [{tls: false}, 'wiz_brew_tls_needed'],
  ]) {
    const r = await run({form});
    assert.equal(r.message, why);
    assert.deepEqual(r.routes, [], why);
  }

  // Released on the server: one Brew login is entered, the rest comes from the server. The
  // step waits while the station connects and does not take the first good look for final.
  const waiting = status(true, link('waiting'), link('waiting'));
  const told = status(true, link('address', false, TEL), link('address', false, CTL));
  let r = await run({polls: [status(false, link('waiting'), link('waiting')), waiting, told, UP]});
  assert.deepEqual(r.requests[0], {
    route: 'POST /api/setup/brew',
    body: {brew: {host: 'brew.example.test', port: 443, tls: true, username: 2321001, password: 'secret'}, automatic_links: true},
  });
  assert.deepEqual(r.routes.slice(1), Array(5).fill('GET /api/fleet-control'), 'two looks in a row agree');
  assert.deepEqual(r.lines, {
    Brew: ['roam_link_up', true],
    roam_tel_title: ['roam_link_up · ' + TEL, true],
    wiz_brew_control: ['roam_link_up · ' + CTL, true],
  });
  assert.equal(r.message, 'wiz_brew_ok');
  assert.ok(r.done, 'Next becomes the main button');
  assert.deepEqual(r.fleetPosts, [], 'Fleet Control stays as it is while its switch is off');

  // With its switch, Fleet Control goes on once Brew, telemetry and control are all connected.
  r = await run({form: {fleet: true}});
  assert.deepEqual(r.fleetPosts.map(p => p.body), [{enabled: true}]);
  assert.deepEqual(r.lines['Fleet Control'], ['fleet_on', true]);
  assert.equal(r.message, 'wiz_brew_ok');

  // Not released for control: no Fleet Control, and the line says why. The station is not
  // asked again and again: the step ends as soon as nothing can change any more.
  const denied = status(true, link('address', true, TEL), link('denied'));
  r = await run({form: {fleet: true}, polls: [denied]});
  assert.deepEqual(r.fleetPosts, []);
  assert.deepEqual(r.lines.wiz_brew_control, ['link_denied', false]);
  assert.deepEqual(r.lines['Fleet Control'], ['wiz_brew_fleet_later', false]);
  assert.equal(r.message, 'wiz_brew_partial');
  assert.ok(r.done && r.clock < 10000);
  // A server that cannot say where the links are: Manual is needed, Brew itself works.
  r = await run({form: {fleet: true}, polls: [status(true, link('not_offered'), link('not_offered'))]});
  assert.deepEqual([r.lines.roam_tel_title, r.lines.wiz_brew_control], [['link_not_offered', false], ['link_not_offered', false]]);
  assert.deepEqual(r.fleetPosts, []);
  assert.equal(r.message, 'wiz_brew_partial');
  // The announced address refused the login.
  r = await run({form: {fleet: true}, polls: [status(true, link('refused', false, TEL), link('address', true, CTL))]});
  assert.deepEqual(r.lines.roam_tel_title, ['link_refused', false]);
  assert.deepEqual(r.fleetPosts, [], 'all three have to be connected');
  // Everything connected, but the server has no Fleet Control.
  r = await run({form: {fleet: true}, polls: [{...UP, offered: false}]});
  assert.deepEqual(r.fleetPosts, []);
  assert.deepEqual(r.lines['Fleet Control'], ['wiz_brew_no_fleet', false]);
  // Already on (the wizard opened again): nothing is switched, the line shows it.
  r = await run({form: {fleet: true}, polls: [{...UP, enabled: true}]});
  assert.deepEqual(r.fleetPosts, []);
  assert.deepEqual(r.lines['Fleet Control'], ['fleet_on', true]);

  // Without the automatic set-up only Brew is looked at.
  r = await run({form: {auto: false, tls: false}, polls: [status(true, link('no_brew'), link('no_brew'))]});
  assert.equal(r.requests[0].body.automatic_links, false);
  assert.deepEqual(r.lines, {Brew: ['roam_link_up', true]});
  assert.equal(r.message, 'wiz_brew_ok');

  // No Brew connection: the step gives up after 90 s, says so, and switches nothing.
  r = await run({form: {fleet: true}, polls: [status(false, link('waiting'), link('waiting'))]});
  assert.equal(r.message, 'wiz_brew_failed');
  assert.ok(!r.done && r.clock >= 90000 && r.clock < 100000);
  assert.deepEqual(r.fleetPosts, []);
  // Links that never connect: the same wait, then the partial result.
  r = await run({form: {fleet: true}, polls: [told]});
  assert.equal(r.message, 'wiz_brew_partial');
  assert.deepEqual(r.lines.roam_tel_title, ['wiz_brew_wait', false]);
  assert.deepEqual(r.fleetPosts, []);
  // The station restarted and the session is gone.
  r = await run({polls: [401]});
  assert.equal(r.message, 'setup_session');
  assert.ok(!r.done);
  // The station refused the values: its text is shown and nothing is waited for.
  r = await run({save: {ok: false, error: 'brew.password is required'}});
  assert.equal(r.message, 'brew.password is required');
  assert.deepEqual(r.routes, ['POST /api/setup/brew']);

  // Opened again: the saved login is shown without its password. Several networks: not here.
  r = await run({form: {host: '', user: '', pass: ''}, saved: {brew: {host: 'saved.example.test', port: 8443, tls: true, username: 42, password_set: true}, networks: false}});
  assert.deepEqual(r.requests[0].body.brew, {host: 'saved.example.test', port: 8443, tls: true, username: 42, password: ''});
  assert.equal(r.element('wiz-brew-pass').placeholder, 'wiz_brew_pass_keep');
  r = await run({saved: {brew: null, networks: true}, polls: [UP]});
  assert.ok(r.element('wiz-brew-connect').disabled);

  // The step's texts exist in every language the page is tested in.
  const keys = [...new Set([...step.matchAll(/'(wiz_brew_[a-z_]+)'/g)].map(m => m[1]))];
  assert.ok(keys.length >= 12);
  for (const key of keys) {
    const count = src.split('"' + key + '": "').length - 1;
    assert.equal(count, 5, key + ' in en, de, es, pt and fr');
  }
  console.log('Setup wizard Brew step checks passed.');
})().catch(error => { console.error(error); process.exitCode = 1; });

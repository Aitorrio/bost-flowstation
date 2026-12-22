#!/usr/bin/env node
'use strict';
// Exercise the same passband limits as dual_carrier::max_carrier_delta.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const source = fs.readFileSync(path.join(__dirname, '../crates/tetra-entities/src/net_dashboard/html.rs'), 'utf8');
const start = source.indexOf('let dcState={');
const end = source.indexOf('function onVcDualCarrierChange()', start);
assert.ok(start > 0 && end > start);
const field = {};
const ctx = vm.createContext({
  document: {getElementById: id => id === 'vc-secondary-carrier' ? field : {}},
  vcNum: () => 1000, t: () => '',
});
const state = vm.runInContext(source.slice(start, end) + ';dcState', ctx);
assert.equal(state.passband_max_delta, 21);
for (const [rate, delta] of [[512000, 17], [600000, 21], [1000000, 37], [614999, 21], [615000, 22]]) {
  assert.equal(ctx.dcMaxDelta(rate), delta);
  state.sample_rate_hz = rate;
  ctx.updateVcDualHint();
  assert.equal(field.min, 1000 - delta);
  assert.equal(field.max, 1000 + delta);
  assert.equal(ctx.clampSecondaryCarrier(1000, 2000, rate), field.max);
  assert.equal(ctx.clampSecondaryCarrier(1000, 0, rate), field.min);
  assert.equal(ctx.clampSecondaryCarrier(3999, 4000, rate), 3998);
  assert.equal(ctx.clampSecondaryCarrier(0, -1, rate), 1);
}
console.log('Dual-carrier passband and edge checks passed.');

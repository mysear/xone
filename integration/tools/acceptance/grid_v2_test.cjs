#!/usr/bin/env node
'use strict';
// Keep route and response amounts mutually consistent. The original contracts
// must still reject overclaimed output and nonminimal exact-output input.
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const assert = require('node:assert/strict');
const {spawnSync} = require('node:child_process');
const [input, directory] = process.argv.slice(2);
const grid = JSON.parse(fs.readFileSync(input));
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'grid-v2-'));
try {
  const cases = new Map();
  for (const [id, kind] of [
    ['ethereum-uniswap-v2', 'EXACT_IN'], ['ethereum-uniswap-v2-dai-weth', 'EXACT_OUT'],
    ['bsc-pancake-v2', 'EXACT_OUT'], ['base-aerodrome-v2', 'EXACT_IN'], ['optimism-velodrome-v2', 'EXACT_OUT'],
  ]) {
    const report = JSON.parse(fs.readFileSync(path.join(directory, id, 'report.json')));
    const pool = report.parser_baseline.body.pools[0].pool_id;
    const {response} = grid.rows.find(({response: r}) => {
      const route = r?.routes?.[0];
      return r?.kind === kind && (route?.path ?? route)?.edges?.[0]?.pool_id === pool;
    });
    const route = response.routes[0];
    if (kind === 'EXACT_IN') {
      const inflated = String(BigInt(response.grossBuyAmount) + 1n);
      response.grossBuyAmount = route.amount_out = route.path.amount_out = inflated;
      cases.set(id, 'swap reverted: 0x');
    } else {
      const inflated = String(BigInt(response.requiredSellAmount) + 1n);
      response.requiredSellAmount = route.amount_in = route.amounts[0] = inflated;
      cases.set(id, 'adjacent swap succeeded');
    }
  }
  const tampered = path.join(tmp, 'tampered.json'), output = path.join(tmp, 'rejections.json');
  fs.writeFileSync(tampered, JSON.stringify(grid));
  const child = spawnSync(process.execPath, [path.join(__dirname, 'grid_v2.cjs'), tampered, directory, output],
    {encoding: 'utf8', timeout: 120000});
  assert.equal(child.status, 1, child.stderr?.slice(0, 500));
  const result = JSON.parse(fs.readFileSync(output));
  assert.deepEqual(result.rows, []);
  for (const {archive_id: id, error} of result.errors) {
    assert(cases.has(id) && error.includes(cases.get(id)), id + ': ' + error);
    cases.delete(id);
  }
  assert.equal(cases.size, 0);
  console.log('Rejected all five inconsistent V2 quotes at swap boundaries.');
} finally {
  fs.rmSync(tmp, {recursive: true, force: true});
}

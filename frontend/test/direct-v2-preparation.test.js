import assert from 'node:assert/strict';
import test from 'node:test';
import {readFile} from 'node:fs/promises';
import {join} from 'node:path';
import {rehash, withAllowance} from './direct-v2-funding.js';
import {directV2PreparationMatches, directV2PreparationPool, parseQuoteResponse} from '../src/model.js';

// These fixtures are generated from the real quote and preparation handlers.
// Pin only the local test clock; keep the signed-over values unchanged.
const dir = process.env.XONE_DIRECT_V2_FIXTURE_DIR;
const flip = h => h.slice(0, -1) + (h.endsWith('0') ? '1' : '0');
const more = n => String(BigInt(n) + 1n);

test('DirectV2 requires explicit pool admission', () => {
  const edge = {protocol:'pancake-v2', pool_id:'0x'+'ab'.repeat(20)};
  const q = {chainKey:'evm:56', routes:[{path:{edges:[edge]}}]};
  const pool = {poolId:edge.pool_id, protocol:edge.protocol, available:true, execution:{evmPreparation:true}};
  assert.equal(directV2PreparationPool(q, {chainKey:q.chainKey, pools:[pool]}), null);
});

for (const id of [56, 8453, 10]) {
  for (const direction of ['forward', 'reverse']) {
    for (const kind of ['EXACT_IN', 'EXACT_OUT']) {
      const name = [id, direction, kind].join('-');
      test('DirectV2 API '+name, {skip:!dir && 'set XONE_DIRECT_V2_FIXTURE_DIR to the Rust export'}, async t => {
        const {options, q, fields, fees, ready, blocked, now} =
          parseQuoteResponse(await readFile(join(dir, name+'.json'), 'utf8'));
        const chain = options.chains[0];
        const current = t.mock.method(Date, 'now', () => now);
        const matches = p => directV2PreparationMatches(p, q, fields, chain, fees);
        assert.equal(directV2PreparationPool(q, chain)?.poolId, ready.poolId);
        assert.equal(await matches(ready), true);
        assert.equal(await matches(blocked), true);
        if (id === 8453) {
          const max = (1n << 256n) - 1n;
          for (const mode of ['PRESERVE_MAX','DECREMENT']) {
            for (const allowance of [max-1n, max]) {
              const [p, catalog] = withAllowance(ready, chain, mode, allowance);
              assert.equal(await directV2PreparationMatches(p, q, fields, catalog, fees),
                allowance !== max || mode === (direction === 'forward' ? 'PRESERVE_MAX' : 'DECREMENT'));
            }
          }
        }
        assert.equal(await directV2PreparationMatches(ready, q, {...fields, recipient:fields.caller}, chain, fees), false);
        assert.equal(await directV2PreparationMatches(ready, q, fields, chain,
          {...fees, max_network_fee:more(fees.max_network_fee)}), false);
        const catalog = structuredClone(chain);
        catalog.pools[0].execution.directV2Router.executor.target = fields.caller;
        assert.equal(await directV2PreparationMatches(ready, q, fields, catalog, fees), false);
        const changes = {
          recipient:p => { p.recipient = fields.caller; },
          pool:p => { p.poolStateHash = flip(p.poolStateHash); },
          spend:p => { p.requiredInput = p.component.required_input = more(p.requiredInput); },
          approval:p => { p.callerApproval.spender = fields.caller; },
          allowance:p => { p.allowancePolicy.mode = p.component.allowance_policy.mode =
            p.allowancePolicy.mode === 'DECREMENT' ? 'PRESERVE_MAX' : 'DECREMENT'; },
          wire:p => { p.unsignedTransaction = p.component.unsigned_transaction = flip(p.unsignedTransaction); },
          data:p => { p.transaction.data = p.component.rpc_transaction.data =
            p.component.transaction.data = flip(p.transaction.data); },
          chain:p => { p.transaction.chainId = p.component.rpc_transaction.chainId = '0x1'; },
          verified:p => { p.independentExecutionVerified = true; },
          production:p => { p.productionReady = true; },
        };
        if (id !== 56) {
          changes.reserve = p => { p.opFees.total_reserve = p.component.op_fees.total_reserve = more(p.opFees.total_reserve); };
          changes.oracle = p => { p.opFees.oracle_code_sha256 = p.component.op_fees.oracle_code_sha256 =
            flip(p.opFees.oracle_code_sha256); };
        }
        for (const [key, change] of Object.entries(changes)) {
          const p = structuredClone(ready);
          change(p);
          rehash(p);
          assert.equal(await matches(p), false, key);
        }
        const leak = structuredClone(blocked);
        leak.unsignedTransaction = leak.component.unsigned_transaction = ready.unsignedTransaction;
        rehash(leak);
        assert.equal(await matches(leak), false);
        current.mock.mockImplementation(() => q.validity.expiresAtMs);
        assert.equal(await matches(ready), false);
      });
    }
  }
}

'use strict';

// node integration/tools/acceptance/arbitrum_v3_split_bound.cjs <split-dir>/report.json
const assert = require('node:assert/strict');
const fs = require('node:fs');
const {swap} = require('./arbitrum_v3_oracle.cjs');
const total = 3_000_000n;
const liquidity = 10n ** 9n;

function analyze(mode,direction,rows) {
  const exactOut = mode === 'EXACT_OUT';
  const reverse = direction === 'ONE_FOR_ZERO';
  const better = (a,b) => exactOut ? a < b : a > b;
  function quote(n,fee) {
    // A missing leg contributes zero. With one input atom the fee also
    // consumes the entire input, so zero is only a bound, not a witness.
    if (n===0n || (!exactOut && n===1n)) return 0n;
    const result = swap(n,reverse,exactOut,fee,liquidity);
    return exactOut ? result.input : result.output;
  }
  function point(amount500) {
    const amount3000 = total-amount500;
    const low = quote(amount500,500), high = quote(amount3000,3000);
    return {amount500,amount3000,low,high,gross:low+high,
      valid:(amount500===0n || low>0n) && (amount3000===0n || high>0n)};
  }

  // Validate the original leg amounts and receipts, without trusting the
  // replay's ranking summaries as the source of the optimum.
  const cases = rows.map(row=>{
    const {candidates,selectedPlanHash,scenario} = row;
    assert.equal(candidates.length,row.attempts);
    assert(candidates.length>=1 && candidates.length<=16);
    if (scenario==='budget') assert.equal(candidates.length,1);
    else assert(candidates.some(c=>c.legs.length===2));
    assert.equal(new Set(candidates.map(c=>c.planHash)).size,candidates.length);
    assert.equal(row.ranking.netWinner,selectedPlanHash);
    assert.equal(row.ranking.scores.length,candidates.length);
    const executed = candidates.map(({planHash,legs,input,output,posterGas,ganacheReceipt})=>{
      assert.match(planHash,/^[0-9a-f]{64}$/);
      assert.match(ganacheReceipt,/^0x[0-9a-f]{64}$/);
      assert.equal(posterGas,scenario==='expensive' && legs.length===2 ? '1200000' : '321');
      assert(legs.length===1 || legs.length===2);
      assert.equal(new Set(legs.map(l=>l.fee)).size,legs.length);
      let assigned = 0n;
      for (const leg of legs) {
        assert([500,3000].includes(leg.fee));
        assert.match(leg.amount,/^[1-9][0-9]{0,6}$/);
        const n = BigInt(leg.amount);
        assert(n<=total);
        assert.equal(exactOut ? leg.output : leg.input,leg.amount);
        assert.equal(exactOut ? leg.input : leg.output,String(quote(n,leg.fee)));
        assigned += n;
      }
      assert.equal(assigned,total);
      const p = point(BigInt(legs.find(l=>l.fee===500)?.amount ?? '0'));
      assert(p.valid);
      assert.equal(exactOut ? output : input,String(total));
      assert.equal(exactOut ? input : output,String(p.gross));
      const score = row.ranking.scores.find(s=>s.planHash===planHash);
      assert.equal(score.amount500,String(p.amount500));
      assert.equal(score.gross,String(p.gross));
      if (planHash===selectedPlanHash) {
        assert.equal(row.input,input);
        assert.equal(row.output,output);
        assert.equal(row.ganacheReceipt,ganacheReceipt);
      }
      return {...p,planHash};
    });
    const selected = executed.find(p=>p.planHash===selectedPlanHash);
    assert(selected);
    const bestExecuted = executed.reduce((a,b)=>better(b.gross,a.gross) ? b : a);
    return {scenario,selected,bestExecuted};
  });

  // Each single-pool gross amount is nondecreasing in its allocation.
  // For x in [a,b], use b in the 500 pool and total-a in the 3000 pool
  // for an output upper bound. The opposite endpoints bound input below.
  let witness = point(0n);
  let visited = 0n, pruned = 0n;
  function visit(a,b) {
    const bound = exactOut ? a.low+b.high : b.low+a.high;
    if (!better(bound,witness.gross)) {
      pruned += b.amount500-a.amount500+1n;
      return;
    }
    const x = (a.amount500+b.amount500)/2n;
    const mid = point(x);
    visited++;
    if (mid.valid && better(mid.gross,witness.gross)) witness = mid;
    if (a.amount500<x) visit(a,point(x-1n));
    if (x<b.amount500) visit(point(x+1n),b);
  }
  visit(point(0n),point(total));
  assert.equal(visited+pruned,total+1n);
  function describe({amount500,amount3000,gross,planHash}) {
    const gapAtoms = exactOut ? gross-witness.gross : witness.gross-gross;
    assert(gapAtoms>=0n);
    return {planHash,amount500,amount3000,gross,gapAtoms};
  }
  return {mode,direction,domain:total+1n,visited,pruned,witness:describe(witness),
    cases:cases.map(({scenario,selected,bestExecuted})=>({
      scenario,selected:describe(selected),bestExecuted:describe(bestExecuted)
    }))};
}

assert.equal(process.argv.length,3,'expected a --split report.json path');
const report = JSON.parse(fs.readFileSync(process.argv[2],'utf8'));
assert.equal(report.scope,'CONTROLLED_V3_LOCAL_SHANGHAI_SUBSET_WITH_MOCK_POSTER_FEES');
assert.equal(report.publicTransactionsSubmitted,false);
assert.equal(report.nitroVerified,false);
assert.equal(report.rows.length,12);
const bounds = [];
for (const mode of ['EXACT_IN','EXACT_OUT']) {
  for (const direction of ['ZERO_FOR_ONE','ONE_FOR_ZERO']) {
    const rows = report.rows.filter(r=>r.mode===mode && r.direction===direction);
    assert.deepEqual(rows.map(r=>r.scenario).sort(),['budget','expensive','split']);
    bounds.push(analyze(mode,direction,rows));
  }
}
console.log(JSON.stringify({scope:'V3_TWO_POOL_INTEGER_GROSS_ONLY',netOptimalityProven:false,bounds},
  (_,v)=>typeof v==='bigint' ? String(v) : v,2));

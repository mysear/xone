import assert from 'node:assert/strict';
import {keccak256} from '../src/keccak.js';
import {v3ReceiptWire} from '../src/model.js';

// Public synthetic vectors only. For the test point G and R=G, s=z+x(G).
// The same call with R=G and signer 2G has s=z+2*x(G).
export const testPayer='0x7e5f4552091a69125d5dfcb7b8c2659029395bdf';
export function testEnvelopes(t,unsigned){
  assert.equal(t.from,testPayer);
  const n=0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
  const r=0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798n;
  const z=BigInt(keccak256(unsigned));
  const template={transaction:t,transactionContext:{chain_id:t.chainId,nonce:t.nonce,gas_limit:t.gas,
    gas_price:t.maxFeePerGas,max_priority_fee_per_gas:t.maxPriorityFeePerGas}};
  function encode(s){
    return v3ReceiptWire(template,s>n/2n?1n:0n,r,s>n/2n?n-s:s);
  }
  return {signedTransaction:encode((z+r)%n),foreign:encode((z+2n*r)%n)};
}

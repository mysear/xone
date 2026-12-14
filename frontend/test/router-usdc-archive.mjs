// Read the committed capture directly, without relying on an unpacked replay.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {readFile} from 'node:fs/promises';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {v3WireHash} from '../src/keccak.js';

const catalog='integration/test/source/deployment-catalog';
const archive=await readFile(new URL('../../'+catalog+'/evidence/ethereum-uniswap-26511767.tar.gz',import.meta.url));
const sha=data=>createHash('sha256').update(data).digest('hex');
assert.equal(sha(archive),'48f6a43e8837cbb63b4a11c12164308932b7436bdd98f6680c9fbe70fa0dcdd1');
const member=catalog+'/evm-continuation-v2/ethereum.2nsy6ES2/prestate-evidence.json';
const bytes=execFileSync('tar',['-xzOf','-',member],{input:archive,maxBuffer:2<<20});
assert.equal(sha(bytes),'561a0bbb195ed2a469777e0fdb75a3c16d924f796533e7af7ba1f68c2fe2b236');
export const evidence=JSON.parse(bytes);
export const header=evidence.block;
assert.equal(evidence.chain_id,'1');
assert.equal(Number(header.number),26511767);
assert.equal(header.hash,'0x48ab82e7129eccd5b626d74dbdb9d60f5e3825272f7f89b1afa89b2c8df8abef');
assert.equal(evmHeaderHash('0x1',header),header.hash);

export const token='0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48';
export const logic='0x43506849d7c04f9138d1a2050bbf3a0c054402dd';
export const pointer='0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3';
function deployment(address,digest,hash){
  const entry=evidence.deployments.find(row=>row.address===address);
  assert.equal(sha(Buffer.from(entry.code.slice(2),'hex')),digest);
  assert.equal(v3WireHash(entry.code),hash);
  assert.equal(entry.proof.codeHash,hash);
  return entry;
}
export const proxy=deployment(token,'c1bcd4dc4f30c4dcf6c9fe462abeaf2efefc065dcb4dec74996e471f1ce219b4',
  '0xd80d4b7c890cb9d6a4893e6b52bc34b56b25335cb13716e0d1d31383e6b41505');
export const implementation=deployment(logic,'21a831a7cff1a353b295490f43a66e48e55d1c76c60cd89b24138efd8e8b7c8a',
  '0xcdfb7d322961af3acae7a8f7ee8b69c205b36f576cc5b077f170c7eb8ecbe3ea');

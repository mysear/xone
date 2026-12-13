// Mirrors the explicit isolated VM identity in evm_preparation/tests.rs.
// Test-only public identity. Never send it funds or persist signed bytes.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';

const {ethers}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const payer=new ethers.Wallet(ethers.utils.id('xone-pancake-v3-browser-local-fixture-only'));
const other=ethers.Wallet.createRandom();

export async function pancakeTestSignature(p,foreign=false){
  assert(p.transaction.from===payer.address.toLowerCase(),
    'Regenerate the isolated VM export with XONE_PANCAKE_BROWSER_FIXTURE=1');
  const {type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList}=
    ethers.utils.parseTransaction(p.unsignedTransaction);
  const tx={type,chainId,to,value,data,nonce,gasLimit,maxFeePerGas,maxPriorityFeePerGas,accessList};
  assert(type===2 && chainId===56 && value.isZero() && to.toLowerCase()===p.transaction.to &&
    data===p.transaction.data && ethers.utils.serializeTransaction(tx)===p.unsignedTransaction);
  return (foreign?other:payer).signTransaction(tx);
}

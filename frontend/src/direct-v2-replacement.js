import {encodeBlockTransaction,checkInclusion} from './evm-block-transactions.js';
import {readV3BlockReceipts,request} from './evm-wallet.js';
import {verifyEvmSigner} from './evm-signer.js';

function verify(ok){
  if(!ok)throw Error('无法核验消耗相同 nonce 的交易。');
}

// The caller has proved that the EOA nonce crossed the expected value in
// this block. A crossing alone is not evidence of a signed replacement:
// e.g. EIP-7702 can also advance an authority's nonce.
export async function findReplacementCall(provider,header,{chainId,from,nonce},hash,check,original){
  const block=structuredClone(header);
  check();
  verify(block.transactions.length>0 && block.transactions.length<=4096 && !block.transactions.includes(hash));
  const [fullBlock,rows]=await Promise.all([
    request(provider,'eth_getBlockByHash',[block.hash,true]),
    readV3BlockReceipts(provider,block,check)
  ]);
  check();
  const txs=fullBlock.transactions;
  verify(Array.isArray(txs) && txs.length===block.transactions.length);
  let candidate=-1;
  for(const [i,tx] of txs.entries()){
    if(tx.type==='0x7e' || tx.from!==from || tx.nonce!==nonce)continue;
    verify(candidate===-1);
    candidate=i;
  }
  // Even if no matching sender was reported, authenticate the entire block.
  const index=candidate<0?0:candidate,tx=txs[index];
  const signedHex=encodeBlockTransaction(chainId,tx);
  await checkInclusion({chainId,block,fullBlock,rows,index,signedHex},check);
  check();
  if(candidate<0)return null;

  // RPC from is not a consensus field. Recover the signer from the same
  // fields used to build the trie leaf, including access and authorization lists.
  const legacy=tx.type==='0x0';
  const parity=legacy?((BigInt(tx.v)-27n)&1n):BigInt(tx.yParity??tx.v);
  verify(tx.hash!==hash && (!legacy || tx.yParity==null || tx.yParity==='0x'+parity.toString(16)));
  verifyEvmSigner(encodeBlockTransaction(chainId,tx,true),from,parity,BigInt(tx.r),BigInt(tx.s));
  const result={reference:{transactionHash:tx.hash,blockNumber:String(BigInt(block.number)),blockHash:block.hash},
    to:tx.to,value:tx.value,input:tx.input};
  if(original){
    // Only fee caps can change. A self-transfer, a different gas limit,
    // or an access list is still a replacement, but not a repriced swap.
    // A protected legacy transaction commits the chain ID through v even
    // when the RPC omits chainId. Never treat v=27/28 as a local reprice.
    const changed=legacy?BigInt(tx.v)>=35n && tx.gasPrice!==original.gasPrice:
      tx.type==='0x2' && Array.isArray(tx.accessList) && !tx.accessList.length &&
      (tx.maxFeePerGas!==original.maxFeePerGas || tx.maxPriorityFeePerGas!==original.maxPriorityFeePerGas);
    result.repriced=tx.type===original.type && chainId===original.chainId &&
      tx.to===original.to && tx.input===original.data && tx.value===original.value && tx.gas===original.gas &&
      changed;
  }
  return result;
}

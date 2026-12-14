// A disposable ledger for both the API snapshot and the wallet reads.
// Only the test driver can execute a checked approval on this ledger.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {keccak256} from '../src/keccak.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {reviewApprovalReceipt,reviewApprovalWitness,validateApprovalPackage} from '../src/evm-approval-receipt.js';
import {rebuild} from './router02-settle-vm.mjs';

const ganache=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ganache');
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const hex=n=>'0x'+BigInt(n).toString(16);
const pinned=new Set(['eth_call','eth_getProof','eth_getBalance','eth_getCode','eth_getTransactionCount']);

export async function createApprovalVm(pathCase,allowance){
  const {fixture:{state_anchor:anchor,accounts},transaction:{from,to},path:[sell]}=pathCase;
  assert.equal(anchor.chain_key,'evm:31337');
  assert(['0','1'].includes(allowance));
  const slot=keccak256('0x'+word(to)+word(keccak256('0x'+word(from)+word(2))));
  const token=accounts.find(account=>account.address===sell);
  assert(token.storage.some(row=>row.slot===slot && BigInt(row.value)===(1n<<256n)-1n));
  const vm=ganache.provider({logging:{quiet:true},wallet:{deterministic:true,totalAccounts:1},
    chain:{chainId:31337,networkId:31337,hardfork:'shanghai',time:new Date((anchor.timestamp-3600)*1000)},
    miner:{timestampIncrement:1,instamine:'eager'}});
  const rpc=(method,...params)=>vm.request({method,params});
  const block=tag=>rpc('eth_getBlockByNumber',tag,false);
  const balance=async()=>BigInt(await rpc('eth_getBalance',from,'latest'));
  const nonce=async()=>BigInt(await rpc('eth_getTransactionCount',from,'latest'));
  async function approved(){
    const value=await rpc('eth_getStorageAt',sell,slot,'latest');
    const stored=value==='0x'?0n:BigInt(value);
    const data='0xdd62ed3e'+word(from)+word(to);
    assert.equal(BigInt(await rpc('eth_call',{from,to:sell,data},'latest')),stored);
    return String(stored);
  }
  // Ganache reads by height. Resolve each hash against the canonical
  // block first, including the wallet's deliberate unknown-block probes.
  async function request({method,params=[]}){
    if(method==='eth_requestAccounts'||method==='eth_accounts')return rpc('eth_accounts');
    if(method==='eth_chainId'||method==='eth_getBlockByNumber'||
      (method==='eth_getTransactionCount' && params[1]==='pending'))return rpc(method,...params);
    assert(pinned.has(method),method);
    const pin=params.at(-1);
    assert.equal(pin.requireCanonical,true);
    const header=await rpc('eth_getBlockByHash',pin.blockHash,false);
    if(!header)return null;
    assert.equal((await block(header.number)).hash,pin.blockHash);
    return rpc(method,...params.slice(0,-1),header.number);
  }
  function reader(){
    return {async request(req){
      const {method,params}=req;
      if(method==='eth_getTransactionByHash'||method==='eth_getTransactionReceipt')return rpc(method,...params);
      if(method==='eth_getBlockReceipts'){
        const header=await rpc('eth_getBlockByHash',params[0],false);
        return Promise.all(header.transactions.map(hash=>rpc('eth_getTransactionReceipt',hash)));
      }
      const result=await request(req);
      if(result===null)throw Object.assign(Error('unknown block'),{code:-32000});
      return result;
    }};
  }
  try{
    assert.equal(await rpc('eth_chainId'),'0x7a69');
    assert.deepEqual(await rpc('eth_accounts'),[from]);
    const genesisHash=(await block('0x0')).hash;
    await rebuild(rpc,accounts);
    await rpc('evm_setAccountStorageAt',sell,slot,'0x'+word(allowance));
    await rpc('evm_mine',anchor.timestamp);
    const header=await block('latest');
    assert.equal(header.hash,evmHeaderHash('0x7a69',header));
    assert.equal(Number(header.timestamp),anchor.timestamp);
    assert.equal(await approved(),allowance);
    // A marker account changes the root without touching the route.
    const marker='0x0000000000000000000000000000000000000040';
    assert(!accounts.some(a=>a.address===marker));
    await rpc('evm_setAccountBalance',marker,'0x1');
    const head=await block('latest');
    assert.equal(head.parentHash,header.hash);
    assert.notEqual(head.stateRoot,header.stateRoot);
    assert.equal(head.hash,evmHeaderHash('0x7a69',head));
    async function execute(approval){
      const {transaction,amount}=validateApprovalPackage(approval);
      assert.equal(approval.chainKey,anchor.chain_key);
      assert.equal(approval.quoteBlockHash,header.hash);
      assert.equal(approval.blockHash,head.hash);
      assert.equal((await block('latest')).hash,head.hash);
      assert.equal(approval.observedAllowance,allowance);
      assert.equal(approval.owner,from);
      assert.equal(approval.spender,to);
      assert.equal(approval.token,sell);
      assert.equal(await approved(),allowance);
      const before=await balance(),count=await nonce();
      const hash=await rpc('eth_sendTransaction',{...transaction,type:'0x2',nonce:hex(count),
        gas:hex(100000),maxFeePerGas:hex(2000000000),maxPriorityFeePerGas:hex(1000000000)});
      const receipt=await rpc('eth_getTransactionReceipt',hash);
      assert.equal(receipt.status,'0x1');
      const feeWei=String(BigInt(receipt.gasUsed)*BigInt(receipt.effectiveGasPrice));
      assert.equal(before-await balance(),BigInt(feeWei));
      assert.equal(await nonce(),count+1n);
      assert.equal(await approved(),amount);
      const result=await reviewApprovalReceipt(reader(),approval,hash,()=>true);
      assert.equal(result.status,'SUCCESS');
      assert.equal(result.blockHash,receipt.blockHash);
      assert.equal(result.feeWei,feeWei);
      assert.equal(result.blockAllowance,amount);
      assert.equal(result.currentAllowance,amount);
      // Two independent reads of one VM do not establish network finality.
      const pair=await reviewApprovalWitness(reader(),reader(),approval,hash,()=>true);
      assert.deepEqual(pair,{...result,witness:true,coverage:null,checkpoint:null});
      return {hash,blockHash:receipt.blockHash,allowanceAfter:amount,feeWei};
    }
    return {state:{header,slot,allowance,genesisHash},request,execute,close:()=>vm.disconnect()};
  }catch(error){
    await vm.disconnect();
    throw error;
  }
}

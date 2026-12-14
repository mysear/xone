// A disposable ledger for both the API snapshot and the wallet reads.
// Only the test driver can execute checked approvals and swaps on this ledger.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {keccak256} from '../src/keccak.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {reviewApprovalReceipt,reviewApprovalWitness,validateApprovalPackage} from '../src/evm-approval-receipt.js';
import {signRouter02Wallet,router02ReviewPackage,reviewRouter02WalletReceipt,reviewRouter02Witness} from '../src/evm-wallet.js';
import {rebuild} from './router02-settle-vm.mjs';
import {reviewRepricedSwap} from './router02-repriced-swap.mjs';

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
      if(['eth_getTransactionByHash','eth_getTransactionReceipt','eth_getBlockByHash'].includes(method))
        return rpc(method,...params);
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
    let header=await block('latest');
    assert.equal(header.hash,evmHeaderHash('0x7a69',header));
    assert.equal(Number(header.timestamp),anchor.timestamp);
    assert.equal(await approved(),allowance);
    // A marker account changes the root without touching the route.
    const marker='0x0000000000000000000000000000000000000040';
    assert(!accounts.some(a=>a.address===marker));
    let head,grant;
    const state={header,slot,allowance,genesisHash};
    async function advance(){
      await rpc('evm_setAccountBalance',marker,header.number);
      head=await block('latest');
      assert.equal(head.parentHash,header.hash);
      assert.notEqual(head.stateRoot,header.stateRoot);
      assert.equal(head.hash,evmHeaderHash('0x7a69',head));
    }
    await advance();
    async function refresh(){
      // Read the actual receipt block before advancing. No account or
      // allowance override is permitted after the initial fixture setup.
      const mined=await block('latest');
      assert.equal(mined.parentHash,head.hash);
      assert.equal(mined.hash,grant.blockHash);
      assert.equal(mined.hash,evmHeaderHash('0x7a69',mined));
      assert.deepEqual(mined.transactions,[grant.hash]);
      const payerNonce=Number(await nonce());
      assert(Number.isSafeInteger(payerNonce));
      assert.equal(BigInt(payerNonce),BigInt(grant.nonce)+1n);
      header=mined;
      allowance=await approved();
      assert.equal(allowance,grant.allowanceAfter);
      Object.assign(state,{header,allowance,payerNonce,payerBalance:String(await balance())});
      await advance();
      return state;
    }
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
      grant={hash,blockHash:receipt.blockHash,allowanceAfter:amount,feeWei,nonce:String(count)};
      return {...grant};
    }
    async function swap({info,p,q,fields,chain,fees},display){
      assert.match(info.api,/^http:\/\/127\.0\.0\.1:\d+$/);
      assert.equal(q.snapshotRef.block.hash,grant.blockHash);
      assert.equal(p.transaction.from,from);
      assert.equal(p.transaction.to,to);
      assert.equal(p.transaction.chainId,'0x7a69');
      assert.equal(p.inputLimit,grant.allowanceAfter);
      assert.equal(await approved(),p.inputLimit);
      const count=await nonce();
      assert.equal(count,BigInt(grant.nonce)+1n);
      assert.equal(BigInt(p.transaction.nonce),count);
      assert.equal((await block('latest')).hash,head.hash);
      // Only this local driver has signing and submission capability.
      const node=reader();
      const signer={request:async req=>{
        if(req.method!=='eth_signTransaction')return node.request(req);
        assert.deepEqual(req.params,[p.transaction]);
        return rpc(req.method,...req.params);
      }};
      const signed=await signRouter02Wallet(signer,p,q,fields,chain,fees,()=>true);
      const {transactionHash:hash,signedTransaction}=signed;
      const endpoint=info.api+'/v1/quotes/'+encodeURIComponent(q.quoteId)+'/preparations/'+p.preparationHash+'/verify-evm';
      const check=await fetch(endpoint,{method:'POST',redirect:'error',signal:AbortSignal.timeout(15000),
        headers:{'Content-Type':'application/json',Authorization:'Bearer '+info.token},body:JSON.stringify(signed)});
      assert.equal(check.status,200);
      const verified=await check.json();
      assert(!JSON.stringify(verified).includes(signedTransaction.slice(2)));
      assert.deepEqual(verified,{transactionHash:hash,signer:from,quoteId:q.quoteId,preparationHash:p.preparationHash,
        submitted:false,productionReady:false,templateMatched:true,signatureVerified:true});
      const archive=await router02ReviewPackage(p,q,fields,chain,fees,hash);
      const tokens=async(token,owner)=>BigInt(await rpc('eth_call',{to:token,data:'0x70a08231'+word(owner)},'latest'));
      const balances=()=>Promise.all([tokens(sell,from),tokens(pathCase.path.at(-1),pathCase.recipient),balance()]);
      const [sold,bought,native]=await balances();
      assert.equal(String(native),state.payerBalance);
      const replacement=await reviewRepricedSwap({rpc,reader,archive,balances,approved,display,
        expired:count===BigInt(pathCase.transaction_context.nonce)+2n});
      assert.deepEqual(await balances(),[sold,bought,native]);
      assert.equal(await approved(),p.inputLimit);
      assert.equal(await rpc('eth_getTransactionByHash',hash),null);
      assert.equal(await rpc('eth_getTransactionCount',from,'pending'),hex(count));
      assert.equal((await block('latest')).hash,head.hash);
      assert.equal(await rpc('eth_sendRawTransaction',signedTransaction),hash);
      const mined=await block('latest');
      assert.equal(mined.parentHash,head.hash);
      assert.deepEqual(mined.transactions,[hash]);
      const result=await reviewRouter02WalletReceipt(reader(),archive,hash,()=>true);
      assert.equal(result.status,'SUCCESS');
      assert.equal(result.blockHash,mined.hash);
      const {status,spent,received,feeWei,allowanceAfter}=result;
      const [left,right,remaining]=await balances();
      assert.equal(await nonce(),count+1n);
      assert.equal(native-remaining,BigInt(feeWei));
      assert.equal(sold-left,BigInt(spent));
      assert.equal(right-bought,BigInt(received));
      assert.equal(spent,q.consumedIn);
      assert.equal(received,q.grossBuyAmount);
      assert.equal(result.allowanceBefore,p.inputLimit);
      assert.equal(allowanceAfter,String(BigInt(p.inputLimit)-BigInt(spent)));
      assert.equal(await approved(),allowanceAfter);
      const pair=await reviewRouter02Witness(reader(),reader(),archive,hash,()=>true);
      for(const key of Object.keys(result))assert.deepEqual(pair[key],result[key]);
      return {hash,blockHash:mined.hash,status,nonce:String(count),spent,received,feeWei,allowanceAfter,replacement};
    }
    return {state,request,execute,refresh,swap,close:()=>vm.disconnect()};
  }catch(error){
    await vm.disconnect();
    throw error;
  }
}

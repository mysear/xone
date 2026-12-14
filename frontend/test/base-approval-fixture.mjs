// Rust uses this same sealed state for its funding RPC and the quote hash.
// The browser and Node tests re-create it independently from the export.
import assert from 'node:assert/strict';
import {readFile} from 'node:fs/promises';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {parseQuoteResponse} from '../src/model.js';
import {accountState,sealBlock} from './direct-v2-block.js';
import {baseCode,baseTokens} from './direct-v2-codes.js';

const {utils:u}=createRequire(import.meta.url)('../../integration/.runtime/stable-reference/node_modules/ethers');
const owner=u.computeAddress(new u.SigningKey(u.id('xone-direct-v2-local-fixture-only')).publicKey).toLowerCase();
const genesis='0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd';
const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>u.hexZeroPad(quantity(n),32);
const abi=new u.Interface(['function balanceOf(address)','function allowance(address,address)','function approve(address,uint256)']);

function state(block,spender,runtime,mode,child=false){
  const balance=String(10n**24n),allowance=mode==='sufficient'?String(10n**22n):mode;
  const {weth,usdc,pointer,implementation}=baseTokens;
  const code={...baseCode({token0:weth,token1:usdc}),[spender]:runtime,[owner]:'0x'};
  const slot=(address,index)=>u.keccak256(u.defaultAbiCoder.encode(['address','uint256'],[address,index]));
  const slots=i=>[[slot(owner,i),BigInt(balance)],[slot(spender,slot(owner,i+1)),BigInt(allowance)]];
  const contracts=[
    [weth,slots(3),code[weth]],[usdc,[...slots(9),[pointer,BigInt(implementation)]],code[usdc]],
    [implementation,[],code[implementation]],[spender,[],runtime]
  ];
  // Distinguish the child's proofs even when the ERC-20 state is unchanged.
  if(child)contracts.push(['0x0000000000000000000000000000000000000040',[[word(1),block.number_or_slot]],'0x6000']);
  const nonce='0x3',nativeBalance=String(10n**19n);
  const trie=accountState(u,owner,nonce,BigInt(nativeBalance),contracts);
  const header={number:quantity(block.number_or_slot),parentHash:block.parent_hash,
    timestamp:quantity(BigInt(block.timestamp_ms)/1000n),baseFeePerGas:'0x3',gasLimit:quantity(30000000),
    gasUsed:'0x0',stateRoot:trie.stateRoot,transactions:[]};
  sealBlock(u,header,[],[],true);
  return {code,trie,wallet:{owner,genesis,header,balance,allowance,nonce,nativeBalance}};
}

if(process.argv[1]===fileURLToPath(import.meta.url)){
  const [name,mode,block]=process.argv.slice(2);
  const variable=name==='slip'?'XONE_BASE_SLIPSTREAM_EXECUTOR_JSON':'XONE_BASE_SPLIT_EXECUTOR_JSON';
  const {runtime,config}=JSON.parse(process.env[variable]);
  process.stdout.write(JSON.stringify(state(JSON.parse(block),config.target,runtime,mode).wallet));
}

export async function baseApprovalFixture({slip=true,exactOut=false,reverse=false,allowance='0'}={}){
  const file=[slip?'slip':'split',reverse,exactOut,allowance].join('-')+'.json';
  const raw=await readFile(join(process.env.XONE_BASE_APPROVAL_DIR,file),'utf8');
  const {quote,options,request,build,runtime,feesRequest,feesBuild}=parseQuoteResponse(raw);
  const chain=options.chains.find(c=>c.chainKey==='evm:8453');
  const block=quote.snapshotRef.block,spender=build.transaction.to;
  let latest=state(block,spender,runtime,allowance);
  assert.equal(latest.wallet.header.hash,block.hash);
  const snapshots=new Map([[block.hash,latest]]);
  const provider={calls:[],approvalCalls:[],fundingProofs:[],async request({method,params=[]}){
    provider.calls.push(method);
    const [arg,option]=params;
    if(method==='eth_chainId')return '0x2105';
    if(method==='eth_accounts'||method==='eth_requestAccounts')return [owner];
    if(method==='eth_getBlockByNumber'){
      if(arg==='0x0')return {number:arg,hash:genesis};
      if(arg==='latest')return structuredClone(latest.wallet.header);
      const snapshot=[...snapshots.values()].find(s=>s.wallet.header.number===arg);
      assert(snapshot);
      return structuredClone(snapshot.wallet.header);
    }
    if(method==='eth_getTransactionCount' && option==='pending')return latest.trie.proof.nonce;
    const pin=method==='eth_getProof'?params[2]:option;
    assert.equal(pin.requireCanonical,true);
    const snapshot=snapshots.get(pin.blockHash);
    if(!snapshot)throw Object.assign(Error('unknown block'),{code:-32000});
    const {code,trie,wallet}=snapshot;
    if(method==='eth_getCode'){
      assert(Object.hasOwn(code,arg));
      return provider.badCode===arg?'0x6000':code[arg];
    }
    if(method==='eth_getBalance'||method==='eth_getTransactionCount'){
      assert.equal(arg,owner);
      return method==='eth_getBalance'?trie.proof.balance:trie.proof.nonce;
    }
    if(method==='eth_getProof'){
      const account=trie.accounts.find(a=>a.address===arg);
      assert(account);
      const storageProof=option.map(key=>{
        const row=account.storageProof.find(s=>s.key===key);
        assert(row);
        return row;
      });
      if(arg===request.sellToken && option.length===2)provider.fundingProofs.push(pin.blockHash);
      return structuredClone({...account,storageProof});
    }
    assert.equal(method,'eth_call');
    assert.equal(arg.to,request.sellToken);
    assert.equal(arg.from,owner);
    if(arg.data===abi.encodeFunctionData('balanceOf',[owner]))return word(provider.empty?0:wallet.balance);
    if(arg.data===abi.encodeFunctionData('allowance',[owner,spender]))
      return word(BigInt(wallet.allowance)+(provider.changed?1n:0n));
    provider.approvalCalls.push(pin.blockHash);
    assert.equal(arg.data,abi.encodeFunctionData('approve',[spender,allowance==='0'?build.binding.max_input:0]));
    return word(1);
  }};
  provider.advance=(amount=latest.wallet.allowance)=>{
    const parent=latest.wallet.header;
    latest=state({number_or_slot:BigInt(parent.number)+1n,parent_hash:parent.hash,
      timestamp_ms:(BigInt(parent.timestamp)+2n)*1000n},spender,runtime,amount,true);
    snapshots.set(latest.wallet.header.hash,latest);
    return structuredClone(latest.wallet.header);
  };
  return {quote,options,chain,build,request,runtime,feesRequest,feesBuild,provider,now:quote.validity.expiresAtMs-4000};
}

// Archived DAI and WETH9 runtimes, synthetic funding and local transactions.
// This checks transferFrom semantics, not a historical swap or public RPC.
import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {verifyEvmStorageProof} from '../src/evm-account-proof.js';
import {evmHeaderHash} from '../src/evm-block-roots.js';
import {routerAllowanceKey,verifyRouterAllowance} from '../src/evm-wallet.js';
import {chain,find,sellToken,buyToken} from './router-token-archive.mjs';

const runtime=createRequire(new URL('../../integration/.runtime/stable-reference/package.json',import.meta.url));
const ganache=runtime('ganache'),{utils}=runtime('ethers');
const erc=new utils.Interface([
  'function allowance(address,address) view returns (uint256)',
  'function balanceOf(address) view returns (uint256)',
  'function approve(address,uint256) returns (bool)',
  'function transferFrom(address,address,uint256) returns (bool)',
  'event Approval(address indexed owner,address indexed spender,uint256 amount)'
]);
const slot=(key,base)=>utils.keccak256(utils.defaultAbiCoder.encode(['address','uint256'],[key,base]));
const max=(1n<<256n)-1n;

async function replay(token,balanceSlot,limit){
  const code=find('eth_getCode',address=>address===token);
  const codeHash=utils.keccak256(code);
  const vm=ganache.provider({chain:{chainId:1,hardfork:'shanghai'},
    wallet:{totalAccounts:3,deterministic:true},logging:{quiet:true}});
  const rpc=(method,...params)=>vm.request({method,params});
  try{
    const [owner,spender,recipient]=await rpc('eth_accounts');
    const balanceKey=slot(owner,balanceSlot);
    const key=slot(spender,slot(owner,balanceSlot+1));
    assert.equal(routerAllowanceKey(chain,token,codeHash,owner,spender),key);
    await rpc('evm_setAccountCode',token,code);
    await rpc('evm_setAccountStorageAt',token,balanceKey,utils.hexZeroPad('0x64',32));
    const send=(from,method,...args)=>rpc('eth_sendTransaction',{
      from,to:token,gas:'0x40000',data:erc.encodeFunctionData(method,args)
    });
    const receipt=hash=>rpc('eth_getTransactionReceipt',hash);
    const approve=()=>send(owner,'approve',spender,limit);
    const debit=n=>send(spender,'transferFrom',owner,recipient,n);
    const read=async(balance,expected)=>{
      const block=await rpc('eth_getBlockByNumber','latest',false);
      assert.equal(evmHeaderHash('0x1',block),block.hash);
      const call=async(method,...args)=>BigInt(await rpc('eth_call',{
        to:token,data:erc.encodeFunctionData(method,args)
      },block.number));
      const amount=await call('allowance',owner,spender);
      assert.equal(amount,expected);
      assert.equal(await call('balanceOf',owner),balance);
      assert.equal(await call('balanceOf',recipient),100n-balance);
      const proof=await rpc('eth_getProof',token,[balanceKey,key],block.number);
      const verify=value=>verifyEvmStorageProof(block.stateRoot,token,proof,codeHash,
        new Map([[balanceKey,balance],[key,value]]));
      assert.equal(verify(amount),true);
      assert.throws(()=>verify(amount^1n));
      return {block,amount};
    };
    const check=(rows,index,before,after,spent)=>verifyRouterAllowance(
      chain,token,codeHash,owner,spender,rows,index,before,after,spent);
    assert.equal((await receipt(await approve())).status,'0x1');
    let prior=await read(100n,limit);
    const remaining=limit===max?max:limit-9n;
    for(const requested of [9n,101n]){
      const spent=requested===9n?9n:0n;
      const row=await receipt(await debit(requested));
      assert.equal(row.status,spent?'0x1':'0x0');
      const current=await read(91n,remaining);
      assert.equal(current.block.hash,row.blockHash);
      assert.equal(current.block.parentHash,prior.block.hash);
      assert.equal(check([row],0,prior.amount,current.amount,spent),true);
      assert.throws(()=>check([row],0,prior.amount,current.amount^1n,spent));
      prior=current;
    }
    if(limit===max){
      // A real same-block approval of the identical amount leaves the
      // endpoint allowance unchanged. The adjacent log must still reject.
      await rpc('miner_stop');
      const transfer=await debit(9n),approval=await approve();
      await rpc('evm_mine');
      const rows=await Promise.all([transfer,approval].map(receipt));
      rows.sort((a,b)=>Number(a.transactionIndex)-Number(b.transactionIndex));
      const index=rows.findIndex(r=>r.transactionHash===transfer);
      const current=await read(82n,max);
      assert.equal(current.block.parentHash,prior.block.hash);
      assert(rows.every(r=>r.status==='0x1' && r.blockHash===current.block.hash));
      const [log]=rows[1-index].logs;
      assert.equal(log.address,token);
      assert.equal(log.topics[0],erc.getEventTopic('Approval'));
      assert.equal(check([rows[index]],0,max,max,9n),true);
      assert.throws(()=>check(rows,index,max,max,9n));
    }
  }finally{await vm.disconnect();}
}
for(const [token,balanceSlot] of [[sellToken,3],[buyToken,2]])
  for(const limit of [19n,max])await replay(token,balanceSlot,limit);
console.log('DAI/WETH9 isolated approvals: finite and MAX, transfer, revert, storage and adjacent Approval verified.');

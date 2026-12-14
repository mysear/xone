import assert from 'node:assert/strict';
import test from 'node:test';
import {ethereumUsdc,routerBalanceSlot,routerAllowanceLayout} from '../src/model.js';
import {routerAllowanceKey,verifyRouterAllowance} from '../src/evm-wallet.js';
import {validateApprovalPackage} from '../src/evm-approval-receipt.js';

const local='evm:31337',adapter='uniswap-v3-swap-router/2';
const tokens=['0x5b1869d9a4c187f2eaa108f3062412ecf0526b24','0xcfeb869f69431e42cdb54a4f4f105c19c080a601'];
const owner='0x90f8bf6a479f320ead074411a4b0e7944ea8c9c1',spender='0xc89ce4735882c9f0f0fe26686c53074e09b0d550';
const deployments=[
  ['d2a365e4e6376d4170fc4e4f0b27eabd13c003a916dff72c992063c5510570f7',
    '0x2d6eabce021ef10b318483ad1eb065e1c5b3150a3101bb1c47a9948c59085647'],
  ['8f328b9e8d860545d5e654a44619de590fabe9ef520e20603fa0ce856b842692',
    '0xf17eb3aeba892daa568123ac1fe58f78ba3c250ab3309b866d750c7e6674e578']
];

test('31337 V3 storage proofs require a fixed deployment and the V3 adapter',()=>{
  for(const token of tokens)for(const [sha,hash] of deployments){
    for(const chain of [local,'evm:1']){
      assert.equal(routerBalanceSlot(chain,token,sha,adapter),0);
      assert.equal(routerBalanceSlot(chain,token,hash,adapter),0);
      assert.deepEqual(routerAllowanceLayout(chain,token,hash,adapter),{slot:1,mode:'DECREMENT'});
      assert.equal(routerAllowanceKey(chain,token,hash,owner,spender,adapter),
        '0x853efc392a14b2627ecd33eebf46a6a7ef8e98537319a07da5a049664f5bb60f');
    }
    const max=(1n<<256n)-1n,rows=[{status:'0x1',logs:[]}];
    assert(verifyRouterAllowance(local,token,hash,owner,spender,rows,0,max,max-1n,1n,adapter));
    assert.throws(()=>verifyRouterAllowance(local,token,hash,owner,spender,rows,0,max,max,1n,adapter));
    for(const [chain,address,version] of [[local,token,undefined],[local,token,'uniswap-v2-router02/1.1.0-beta.0'],
      [local,owner,adapter],['evm:10',token,adapter],['evm:031337',token,adapter]]){
      assert.equal(routerBalanceSlot(chain,address,sha,version),undefined);
      assert.equal(routerAllowanceLayout(chain,address,hash,version),undefined);
    }
    assert.equal(routerAllowanceLayout(local,token,sha,adapter),undefined);
    assert.equal(routerBalanceSlot(local,token,'f'.repeat(64),adapter),undefined);
  }
  const routerHash='0x476f12a64f633ace0a770407de65dce50d3eb237c70815536cb36c92cb1dc697';
  assert.equal(routerBalanceSlot(local,tokens[0],routerHash),1);
  assert.equal(routerBalanceSlot(local,tokens[0],routerHash,adapter),undefined);
  assert.equal(routerBalanceSlot(local,ethereumUsdc.token,ethereumUsdc.hash,adapter),undefined);
});

test('31337 V3 approval packages bind the local token, spender and signed-call chain',()=>{
  const word=n=>BigInt(n).toString(16).padStart(64,'0');
  const grant=(token,target=spender,chainId='0x7a69')=>({
    chainKey:local,executionAdapterVersion:adapter,owner,token,spender:target,
    action:'APPROVE',amount:'5',requiredInput:'5',observedAllowance:'0',signed:false,submitted:false,
    quoteId:word(1),quoteBlockHash:'0x'+word(2),preparationHash:word(3),bindingHash:word(4),
    blockHash:'0x'+word(5),blockNumber:'9',expiresAtMs:1600000000000,
    transaction:{chainId,from:owner,to:token,value:'0x0',data:'0x095ea7b3'+word(target)+word(5)}
  });
  for(const token of tokens)assert.deepEqual(validateApprovalPackage(grant(token)),grant(token));
  assert.throws(()=>validateApprovalPackage(grant(ethereumUsdc.token)));
  assert.throws(()=>validateApprovalPackage(grant(tokens[0],ethereumUsdc.token)));
  assert.throws(()=>validateApprovalPackage(grant(tokens[0],spender,'0x1')));
});

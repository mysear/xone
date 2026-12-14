// Keep the mock wallet's code reads independent of the API's SHA-256 pins.
import {execFileSync} from 'node:child_process';
import {createHash} from 'node:crypto';
import {readFileSync} from 'node:fs';
import assert from 'node:assert/strict';
import {fileURLToPath} from 'node:url';

export const directV2Cases=[56,8453,10].flatMap(id=>['forward','reverse'].flatMap(direction=>
  ['EXACT_IN','EXACT_OUT'].map(kind=>[id,direction,kind].join('-'))));

export const baseTokens={
  weth:'0x4200000000000000000000000000000000000006',
  usdc:'0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
  implementation:'0x2ce6311ddae708829bc0784c967b7d77d19fd779',
  pointer:'0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3'
};

export function baseCode(pool){
  const {weth,usdc,implementation,pointer}=baseTokens;
  assert.deepEqual([pool.token0,pool.token1],[weth,usdc]);
  const file=new URL('../../integration/test/source/deployment-catalog/evm-continuation-v2/'+
    'anchor-iteration-ee66n2qk/base/prestate-evidence-v2.json',import.meta.url);
  const {block,deployments}=JSON.parse(readFileSync(file,'utf8'));
  assert.equal(block.hash,'0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484');
  const proxy=deployments.find(d=>d.address===usdc);
  assert.equal(proxy.proof.storageProof.find(row=>row.key===pointer).value,implementation);
  return Object.fromEntries([weth,usdc,implementation].map(address=>
    [address,deployments.find(d=>d.address===address).code]));
}

export function bscDeployments(){
  const directory='integration/test/source/deployment-catalog';
  const input=readFileSync(new URL('../../'+directory+'/evidence/fixed-evm-2026-11-28.tar.gz',import.meta.url));
  assert.equal(createHash('sha256').update(input).digest('hex'),'4f19190de2bd8da36e0c1b28cfc34544ded0f86f5170a485190b0638fbe61cf4');
  const member=directory+'/evm-continuation-v2/bsc-v2-getter-seed.umiwliu4/prestate-evidence.json';
  return JSON.parse(execFileSync('tar',['-xzOf','-',member],{input,maxBuffer:8<<20})).deployments;
}

function archived(id,block,file){
  const directory='integration/test/source/deployment-catalog';
  const archive=new URL('../../'+directory+'/evidence/'+id+'-exact-source-'+block+'.tar.gz',import.meta.url);
  const member=directory+'/metadata-exact/'+id+'/'+file+'.json';
  return JSON.parse(execFileSync('tar',['-xOf',fileURLToPath(archive),member],{encoding:'utf8'}));
}

export function directV2Codes(chain){
  const [pool]=chain.pools;
  const {executor,factory,implementation}=pool.execution.directV2Router;
  const code={[executor.target]:'0x6002',[pool.token0]:'0x6001',[pool.token1]:'0x6001'};
  if(chain.chainKey==='evm:8453')Object.assign(code,baseCode(pool));
  if(chain.chainKey==='evm:56'){
    const runtime=archived('bsc-pancake-v2',136183024,'compiled-artifact').evm.deployedBytecode.object;
    code[factory]='0x'+runtime;
    code[pool.poolId]='0x'+runtime.slice(3969*2,18950*2);
  }else{
    const [id,block]=chain.chainKey==='evm:8453'?['base-aerodrome-v2',63280446]:['optimism-velodrome-v2',160123776];
    code[factory]=archived(id,block,'factory-code').response.result;
    code[implementation]=archived(id,block,'implementation-code').response.result;
    code[pool.poolId]='0x363d3d373d3d3d363d73'+implementation.slice(2)+'5af43d82803e903d91602b57fd5bf3';
    code['0x420000000000000000000000000000000000000f']='0x6006';
  }
  return code;
}

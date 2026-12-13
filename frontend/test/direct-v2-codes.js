// Keep the mock wallet's code reads independent of the API's SHA-256 pins.
import {execFileSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';

export const directV2Cases=[56,8453,10].flatMap(id=>['forward','reverse'].flatMap(direction=>
  ['EXACT_IN','EXACT_OUT'].map(kind=>[id,direction,kind].join('-'))));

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

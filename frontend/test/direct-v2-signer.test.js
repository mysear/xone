import assert from 'node:assert/strict';
import test from 'node:test';
import {verifyPreparedSigner as verifyDirectV2Signer} from '../src/model.js';
import {keccak256} from '../src/keccak.js';

// Independent ethers v5 recoverAddress(keccak256(serializeTransaction(tx)),
// {r,s,v:27+parity}) vectors. Synthetic scalars, no account or secret.
const x='79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798';
const cases=[
  [64,'0101','0x826c390e6d052273c4ef2436699807601c871d5b','0x1518ea60f41a095786ccc07c80d156543086661a'],
  [192,'a0'+x+'8180','0xea49cc498743a580c187e0b5fe5e87a3159961bd','0x839c80ca164c7e152cd961035d3ce0d1a2166976'],
  [228,'a0'+x+'a0'+'42'.repeat(32),'0x06b71b55d55308eb06f19dfb96116c640b3e7cf2','0x7884b5d58ad5dd7c162826fc43a53994322d0401']
];

function wire(length,suffix=''){
  // Chain 31337 with 500000 gas, priority 1 gwei and max 3 gwei.
  const payload='827a6980843b9aca0084b2d05e008307a12094'+'12'.repeat(20)+
    '80b8'+length.toString(16)+'ab'.repeat(length)+'c0'+suffix;
  const size=payload.length/2;
  return (size>255?'0x02f9':'0x02f8')+size.toString(16).padStart(size>255?4:2,'0')+payload;
}

for(const [length,scalars,even,odd] of cases){
  test('DirectV2 recovers both parities and rejects the wrong payer, data bytes '+length,async()=>{
    for(const [tag,from,other] of [['80',even,odd],['01',odd,even]]){
      const p={ready:true,transaction:{type:'0x2',from},unsignedTransaction:wire(length)};
      const signed=wire(length,tag+scalars), hash=keccak256(signed);
      assert.equal(await verifyDirectV2Signer(p,hash,signed),true);
      await assert.rejects(verifyDirectV2Signer({...p,transaction:{type:'0x2',from:other}},hash,signed),/签名人/);
      await assert.rejects(verifyDirectV2Signer(p,'0x'+'ff'.repeat(32),signed));
      await assert.rejects(verifyDirectV2Signer({...p,unsignedTransaction:wire(length-1)},hash,signed));
    }
  });
}

test('DirectV2 rejects invalid scalars, noncanonical fields and off-curve recovery points',async()=>{
  const p={ready:true,transaction:{type:'0x2',from:cases[0][2]},unsignedTransaction:wire(64)};
  for(const suffix of ['800001','800180','028001','80810101','8001a0'+'ff'.repeat(32),'800501']){
    const signed=wire(64,suffix);
    await assert.rejects(verifyDirectV2Signer(p,keccak256(signed),signed));
  }
});

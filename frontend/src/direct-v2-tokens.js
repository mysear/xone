// SHA-256 pins belong to the preparation, Keccak hashes to the state trie.
// Keep the deployment rules in sync with execution-preparation/evm_rpc/direct_v2.rs.
const weth='0x4200000000000000000000000000000000000006';
const wrapped={balanceSlot:3,allowanceSlot:4,mode:'PRESERVE_MAX'};
const fiat={balanceSlot:9,allowanceSlot:10,mode:'DECREMENT'};
const versions=[
  {...wrapped,chain:'evm:8453',token:weth,
    sha:'667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735',
    hash:'0x8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c'},
  {...fiat,chain:'evm:8453',token:'0x833589fcd6edb6e08f4c7c32d4f71b54bda02913',
    sha:'98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607',
    hash:'0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab',
    implementation:'0x2ce6311ddae708829bc0784c967b7d77d19fd779',
    implementationCode:'0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873'},
  {...wrapped,chain:'evm:10',token:weth,
    sha:'8d75f3282b593592820b73745d79e2efb2dd9e7cf802bafac540f0d07d0caaa6',
    hash:'0x779bbf2a738ef09d961c945116197e2ac764c1b39304b2b4418cd4e42668b173'},
  {...fiat,chain:'evm:10',token:'0x0b2c639c533813f4aa9d7837caf62653d097ff85',
    sha:'82b9f5bf79f2088c128f6881cad81e6d0996ddf79289b2bde7186fe2e55113aa',
    hash:'0xaad43333d28e146557f1c682e8a4226743fb231fdd00a577512233bd9e920008',
    implementation:'0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc',
    implementationCode:'0x24c6e8b8e0aaea31861e014c15e9da1564402d3512eb474d46def8e8bb2b2259'},
  {...wrapped,chain:'evm:56',token:'0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c',
    sha:'e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742',
    hash:'0xb7d84205eaaf83ce7b3940c6beaad6d22790255e34a9a2b486aa8cdfff118fe6'},
  {balanceSlot:1,allowanceSlot:2,mode:'DECREMENT',approvalAfterTransfer:true,
    chain:'evm:56',token:'0x55d398326f99059ff775485246999027b3197955',
    sha:'a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50',
    hash:'0x97a48aa4c129657440dafdacd4c836389734d28cc4a0ca7403e68da660a74a59'}
].map(Object.freeze);

// null rejects a misplaced pin. undefined retains the configured behaviour
// of a different runtime. Base requires these specific versions at both addresses.
export function directTokenVersion(chain,token,digest) {
  const version=versions.find(v=>v.sha===digest || v.hash===digest);
  if(version && version.chain===chain && version.token===token)return version;
  if(chain==='evm:8453' && versions.some(v=>v.chain===chain && v.token===token))return null;
  if(version && !(version.chain==='evm:8453' && version.token===weth))return null;
  return undefined;
}

import assert from 'node:assert/strict';
import test from 'node:test';
import {encodeBlockTransactions} from '../src/evm-block-transactions.js';

// Fixed RLP layouts, using small placeholder integers instead of a wallet.
const address='ab'.repeat(20),slot='cd'.repeat(32),versioned='01'+'ef'.repeat(31);
const block={number:'0x1',hash:'0x'+'11'.repeat(32),transactions:['0x'+'22'.repeat(32)]};
const position={blockNumber:block.number,blockHash:block.hash,transactionIndex:'0x0',hash:block.transactions[0]};
function wire(tx,chain='0x38'){
  return encodeBlockTransactions(chain,block,{...block,transactions:[{...position,...tx}]})[0];
}
const create={type:'0x0',nonce:'0x1',gasPrice:'0x2',gas:'0x5208',to:null,value:'0x0',input:'0x6000',
  v:'0x1b',r:'0x01',s:'0x2'};
const typed={type:'0x2',nonce:'0x1',chainId:'0x38',maxPriorityFeePerGas:'0x2',maxFeePerGas:'0x3',
  gas:'0x5208',to:'0x'+address,value:'0x0',input:'0x',accessList:[],yParity:'0x0',r:'0x1',s:'0x2'};

test('Legacy and typed creations encode an empty destination and respect replay protection',()=>{
  assert.equal(wire(create),'0xcd010282520880808260001b0102');
  assert.equal(wire({...create,type:'0x1',chainId:'0x38',accessList:[],v:'0x0'}),
    '0x01cf3801028252088080826000c0800102');
  assert.throws(()=>wire({...create,v:'0x37'}));
  assert.throws(()=>wire({...typed,nonce:'0x01'}));
  assert.throws(()=>wire({...typed,transactionIndex:'0x1'}));
  assert.throws(()=>wire({...typed,input:'0x'+'00'.repeat(131072)}));
});

test('Blob transactions include the access list, versioned hashes and no sidecar',()=>{
  const tx={...typed,type:'0x3',maxFeePerBlobGas:'0x4',blobVersionedHashes:['0x'+versioned],
    accessList:[{address:typed.to,storageKeys:['0x'+slot]}]};
  assert.equal(wire(tx),'0x03f87e3801020382520894'+address+'8080f838f794'+address+
    'e1a0'+slot+'04e1a0'+versioned+'800102');
  for(const bad of [{to:null},{blobVersionedHashes:[]},{blobVersionedHashes:['0x'+slot]},
    {accessList:[{address:typed.to,storageKeys:['0x1']}]},{accessList:Array(1)}])
    assert.throws(()=>wire({...tx,...bad}));
  assert.throws(()=>wire({...tx,chainId:'0xa'},'0xa'));
});

test('Set-code transactions commit to each signed authorization in order',()=>{
  const auth={chainId:'0x0',address:typed.to,nonce:'0x1',yParity:'0x1',r:'0x2',s:'0x3'};
  const tx={...typed,type:'0x4',authorizationList:[auth]};
  assert.equal(wire(tx),'0x04f83e3801020382520894'+address+'8080c0dbda8094'+address+'01010203800102');
  assert.throws(()=>wire({...tx,authorizationList:[]}));
  assert.throws(()=>wire({...tx,authorizationList:[{...auth,v:'0x0'}]}));
  assert.throws(()=>wire({...tx,type:'0x2'}));
});

test('OP user deposits commit to nonzero mint, source and creation without RPC nonce',()=>{
  const tx={type:'0x7e',sourceHash:'0x'+slot,from:typed.to,to:null,mint:'0x80',value:'0x1',
    gas:'0x5208',input:'0x6000',nonce:'0x7'};
  assert.equal(wire(tx,'0x2105'),'0x7ef841a0'+slot+'94'+address+'8081800182520880826000');
  assert.throws(()=>wire(tx));
  assert.throws(()=>wire({...tx,isSystemTx:true},'0xa'));
  assert.throws(()=>wire({...tx,mint:'0x00'},'0xa'));
});

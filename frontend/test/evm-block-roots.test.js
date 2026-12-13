import assert from 'node:assert/strict';
import test from 'node:test';
import {evmHeaderHash,evmLogsBloom,evmReceiptWire,evmTrieRoot,verifyEvmBlockRoots} from '../src/evm-block-roots.js';
import {keccak256} from '../src/keccak.js';

const zero=n=>'0x'+'00'.repeat(n);
const hash=hex=>keccak256('0x'+hex);
const emptyRow={logs:[],logsBloom:zero(256),status:'0x1',gasUsed:'0x5208',cumulativeGasUsed:'0x5208'};

test('Ordered trie compact paths, embedded children and hash threshold',()=>{
  assert.equal(evmTrieRoot([]),hash('80'));
  assert.equal(evmTrieRoot(['0x01']),hash('c482208001'));
  // RLP(1)=01, RLP(0)=80, hence child 0 ends in 1 and child 8 in 0.
  const branch='c23102'+'80'.repeat(7)+'c23001'+'80'.repeat(8);
  assert.equal(evmTrieRoot(['0x01','0x02']),hash('d5'+branch));
  for(const n of [28,29]){
    const data='ff'.repeat(n),leaf=n===28?'de309c'+data:'df309d'+data;
    const ref=n===28?leaf:'a0'+hash(leaf).slice(2);
    const root=(n===28?'f1':'f3')+'c23102'+'80'.repeat(7)+ref+'80'.repeat(8);
    assert.equal(evmTrieRoot(['0x'+data,'0x02']),hash(root));
  }
  for(const raw of ['0x','0x0','12','0xzz','0xFF',zero(1024*1024+1)])
    assert.throws(()=>evmTrieRoot([raw]));
  assert.throws(()=>evmTrieRoot(Array(4097).fill('0x01')));
});

test('Canyon deposit fields extend the typed receipt only on rollups',()=>{
  const data='01825208b90100'+'00'.repeat(256)+'c0';
  const legacy={...emptyRow,type:'0x0'};
  const deposit={...emptyRow,type:'0x7e',depositNonce:'0x80',depositReceiptVersion:'0x1'};
  assert.equal(evmReceiptWire('0x38',legacy),'0xf90108'+data);
  assert.equal(evmReceiptWire('0x38',{...legacy,type:'0x4'}),'0x04f90108'+data);
  for(const id of ['0x2105','0xa']){
    assert.equal(evmReceiptWire(id,deposit),'0x7ef9010b'+data+'818001');
    for(const changes of [{depositNonce:'0x080'},{depositReceiptVersion:'0x0'},{type:'0x2'}])
      assert.throws(()=>evmReceiptWire(id,{...deposit,...changes}));
    assert.throws(()=>evmReceiptWire(id,{...legacy,type:'0x3'}));
  }
  assert.throws(()=>evmReceiptWire('0x38',deposit));
  assert.throws(()=>evmReceiptWire('0x38',{...legacy,logs:[{address:zero(20),topics:[],data:'0x'}]}));
  assert.throws(()=>evmLogsBloom([{address:zero(20),topics:Array(5).fill(zero(32))}]));
});

test('Header layout, Parlia milliseconds, ordered gas and block bloom are bound',()=>{
  const raw='0xc0',tx=keccak256(raw),r={...emptyRow,type:'0x0',transactionIndex:'0x0',
    transactionHash:tx,blockNumber:'0x1'};
  const block={parentHash:zero(32),sha3Uncles:zero(32),miner:zero(20),stateRoot:zero(32),
    transactionsRoot:evmTrieRoot([raw]),receiptsRoot:evmTrieRoot([evmReceiptWire('0x38',r)]),
    transactions:[tx],logsBloom:r.logsBloom,difficulty:'0x2',number:'0x1',gasLimit:'0x5208',
    gasUsed:r.gasUsed,timestamp:'0x1',extraData:zero(97),mixHash:zero(31)+'01',nonce:zero(8),
    baseFeePerGas:'0x0',milliTimestamp:'0x3e9'};
  function check(header,row=r){
    const hash=evmHeaderHash('0x38',header);
    return verifyEvmBlockRoots('0x38',{...header,hash},[raw],[{...row,blockHash:hash}]);
  }
  assert.equal(check(block),true);
  for(const changes of [{milliTimestamp:'0x3e8'},{extraData:zero(96)},{mixHash:zero(30)+'03e8'},
    {nonce:zero(7)},{gasLimit:'0x5207'},{gasUsed:'0x5207'},{requestsHash:zero(32)},
    {receiptsRoot:zero(32)},{transactionsRoot:zero(32)},{logsBloom:'0x01'+'00'.repeat(255)}])
    assert.throws(()=>check({...block,...changes}));
  assert.throws(()=>check(block,{...r,status:'0x0'}));
  assert.throws(()=>check(block,{...r,gasUsed:'0x5207'}));
});

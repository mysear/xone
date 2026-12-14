import {blockNodeHash,keccak256} from './keccak.js';
import {rlp} from './model.js?v=v3-chain-scope';

// The public RPC may supply both the block and its receipts. Bind each
// observation to the same execution header before using its balances.
const maxItems=4096,maxValue=1024*1024,maxTrieBytes=8*maxValue,maxLogs=16384;
const list=fields=>rlp(fields.join(''),192);
const hash=hex=>blockNodeHash('0x'+hex);
const quantity=n=>'0x'+n.toString(16);
function check(ok){
  if(!ok)throw Error('交易、回执或区块头与收录区块不一致。');
}
function rollup(chain){
  check(['0x1','0x7a69','0x38','0xa','0x2105'].includes(chain));
  return chain==='0xa' || chain==='0x2105';
}
function bytes(value,size){
  check(typeof value==='string' && value.length<=2+2*maxValue && value.length%2===0 &&
    (size===undefined || value.length===2+2*size) && /^0x[0-9a-f]*$/.test(value));
  return value.slice(2);
}
function number(value,bits=64){
  check(typeof value==='string' && value.length<=2+bits/4 && /^0x(?:0|[1-9a-f][0-9a-f]*)$/.test(value));
  return BigInt(value);
}
function integer(value,bits){
  number(value,bits);
  const hex=value.slice(2);
  return rlp(hex==='0'?'':hex.padStart(hex.length+hex.length%2,'0'));
}

// Ethereum's ordered trie keys are RLP(index), not hashes. They are
// prefix-free, so branch values are empty. Short children are nested lists.
function compact(path,leaf){
  const odd=path.length%2;
  return rlp(String((leaf?2:0)+odd)+(odd?'':'0')+path);
}
function child(rows,depth){
  const encoded=node(rows,depth);
  return encoded.length<64?encoded:rlp(hash(encoded).slice(2));
}
function node(rows,depth){
  const first=rows[0];
  if(rows.length===1)return list([compact(first.key.slice(depth),true),rlp(first.value)]);
  let end=depth;
  while(end<first.key.length && rows.every(row=>row.key[end]===first.key[end]))end++;
  if(end>depth)return list([compact(first.key.slice(depth,end),false),child(rows,end)]);
  const groups=Array.from({length:16},()=>[]);
  for(const row of rows)groups[parseInt(row.key[depth],16)].push(row);
  return list([...groups.map(group=>group.length?child(group,depth+1):'80'),'80']);
}
export function evmTrieRoot(values){
  check(Array.isArray(values) && values.length<=maxItems);
  if(!values.length)return hash('80');
  let size=0;
  const rows=values.map((raw,i)=>{
    const value=bytes(raw);
    size+=value.length/2;
    check(value.length>0 && size<=maxTrieBytes);
    return {key:integer(quantity(i)),value};
  });
  return hash(node(rows,0));
}

export function evmHeaderHash(chain,block){
  const op=rollup(chain);
  const field=(key,size)=>rlp(bytes(block[key],size));
  const tail=['baseFeePerGas','withdrawalsRoot','blobGasUsed','excessBlobGas','parentBeaconBlockRoot','requestsHash'];
  const length=tail.findLastIndex(key=>block[key]!=null)+1;
  check((op?length===6:[1,2,5,6].includes(length)) && block.balHash==null && block.slotNumber==null);
  const extra=bytes(block.extraData),mix=bytes(block.mixHash,32);
  if(chain!=='0x38')check(extra.length<=64);
  else{
    // Parlia commits the subsecond offset in mixHash, not as a separate field.
    const millis=BigInt('0x'+mix);
    check(extra.length>=2*97 && extra.length<=2*100*1024 && millis<1000n);
    const time=number(block.timestamp)*1000n+millis;
    check(time<1n<<64n && (block.milliTimestamp==null || number(block.milliTimestamp)===time));
  }
  const fields=[field('parentHash',32),field('sha3Uncles',32),field('miner',20),
    field('stateRoot',32),field('transactionsRoot',32),field('receiptsRoot',32),field('logsBloom',256),
    integer(block.difficulty,256),integer(block.number),integer(block.gasLimit),integer(block.gasUsed),
    integer(block.timestamp),rlp(extra),rlp(mix),field('nonce',8),integer(block.baseFeePerGas,256)];
  if(length>=2)fields.push(field('withdrawalsRoot',32));
  if(length>=5)fields.push(integer(block.blobGasUsed),integer(block.excessBlobGas),field('parentBeaconBlockRoot',32));
  if(length===6)fields.push(field('requestsHash',32));
  return hash(list(fields));
}

function logsBloom(logs,cache){
  check(Array.isArray(logs) && logs.length<=maxLogs);
  let bloom=0n;
  for(const log of logs){
    bytes(log.address,20);
    check(Array.isArray(log.topics) && log.topics.length<=4);
    for(const topic of log.topics)bytes(topic,32);
    for(const data of [log.address,...log.topics]){
      if(!cache.has(data)){
        const digest=keccak256(data);
        let mask=0n;
        for(let i=2;i<14;i+=4)mask|=1n<<BigInt(parseInt(digest.slice(i,i+4),16)&2047);
        cache.set(data,mask);
      }
      bloom|=cache.get(data);
    }
  }
  return '0x'+bloom.toString(16).padStart(512,'0');
}
export function evmLogsBloom(logs){
  return logsBloom(logs,new Map());
}

function receiptWire(op,row,cache){
  const deposit=op && row.type==='0x7e';
  check(deposit || ['0x0','0x1','0x2','0x4'].includes(row.type) || (!op && row.type==='0x3'));
  check((row.status==='0x1' || (row.status==='0x0' && row.logs.length===0)) &&
    row.logsBloom===logsBloom(row.logs,cache));
  let size=0;
  const logs=row.logs.map(log=>{
    const data=bytes(log.data);
    size+=data.length/2;
    check(size<=maxValue);
    return list([rlp(log.address.slice(2)),list(log.topics.map(topic=>rlp(topic.slice(2)))),rlp(data)]);
  });
  const fields=[integer(row.status),integer(row.cumulativeGasUsed),rlp(row.logsBloom.slice(2)),list(logs)];
  if(deposit){
    check(row.depositReceiptVersion==='0x1');
    fields.push(integer(row.depositNonce),integer(row.depositReceiptVersion));
  }else check(row.depositNonce==null && row.depositReceiptVersion==null);
  const raw=(row.type==='0x0'?'':row.type.slice(2).padStart(2,'0'))+list(fields);
  check(raw.length<=maxValue*2);
  return '0x'+raw;
}
export function evmReceiptWire(chain,row){
  return receiptWire(rollup(chain),row,new Map());
}

// rawTransactions are the canonical envelopes reconstructed from the full
// block. This binds the hash-only transaction list to the receipt positions.
export function verifyEvmBlockRoots(chain,block,rawTransactions,receipts){
  const op=rollup(chain),txs=block.transactions;
  check(Array.isArray(txs) && txs.length>0 && txs.length<=maxItems &&
    new Set(txs).size===txs.length && Array.isArray(rawTransactions) && rawTransactions.length===txs.length &&
    Array.isArray(receipts) && receipts.length===txs.length && evmHeaderHash(chain,block)===block.hash);
  let gas=0n,bloom=0n,logIndex=0,txSize=0,receiptSize=0;
  const wires=[],cache=new Map();
  for(let i=0;i<txs.length;i++){
    const raw=bytes(rawTransactions[i]),row=receipts[i];
    txSize+=raw.length/2;
    check(txSize<=maxTrieBytes && raw.length>0 && hash(raw)===txs[i]);
    const type=parseInt(raw.slice(0,2),16);
    check((type>=192 || (type>0 && type<128)) && row.type===quantity(type>=192?0:type));
    const belongs=item=>item.blockHash===block.hash && item.blockNumber===block.number &&
      item.transactionIndex===quantity(i) && item.transactionHash===txs[i];
    const used=number(row.gasUsed);
    gas+=used;
    check(used>0n && gas===number(row.cumulativeGasUsed) && belongs(row) &&
      Array.isArray(row.logs) && row.logs.length+logIndex<=maxLogs);
    for(const log of row.logs){
      check(belongs(log) && log.logIndex===quantity(logIndex++) &&
        (!Object.hasOwn(log,'removed') || log.removed===false));
    }
    const wire=receiptWire(op,row,cache);
    receiptSize+=wire.length/2-1;
    check(receiptSize<=maxTrieBytes);
    wires.push(wire);
    bloom|=BigInt(row.logsBloom);
  }
  check(gas===number(block.gasUsed) && gas<=number(block.gasLimit) && bloom===BigInt(block.logsBloom) &&
    evmTrieRoot(rawTransactions)===block.transactionsRoot && evmTrieRoot(wires)===block.receiptsRoot);
  return true;
}

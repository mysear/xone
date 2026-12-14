import assert from 'node:assert/strict';
import {readdir,readFile} from 'node:fs/promises';
import {join} from 'node:path';

export async function receiptSamples(pending=false){
  const {XONE_LFJ_APPROVAL_RECEIPT_DIR:dir,XONE_LFJ_PREFLIGHT_DIR:preflight}=process.env;
  const read=async (root,name)=>JSON.parse(await readFile(join(root,name),'utf8'));
  const downloads=await read(preflight,'downloads.json');
  const rows=[];
  for(const name of (await readdir(dir)).sort()){
    const match=(pending?/^((single|mixed)-\d+)-(pending|replacedPending|replaced|unseen)\.json$/:
      /^((single|mixed)-\d+)-(approve|reset|absent|revert)\.json$/).exec(name);
    if(!match)continue;
    const [_,id,route,mode]=match;
    const {request,response}=await read(dir,name);
    const quote=await read(preflight,id+'.json');
    const {buildHash}=mode==='reset'?quote.shortAllowance:quote.zeroAllowance;
    const pkg=downloads.find(d=>d.preparationHash===buildHash);
    assert(pkg,name);
    rows.push({id,route,mode,pkg,request,response});
  }
  assert.equal(rows.length,44);
  assert.equal(new Set(rows.map(r=>r.id)).size,11);
  return rows;
}

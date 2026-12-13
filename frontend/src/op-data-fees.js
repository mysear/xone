// As in execution-preparation/src/op_packed_cost.rs, adapted from op-geth
// core/types/rollup_cost.go at 79e9d244748a1201fe686ca8a882b5fe7e173348.
// Copyright 2022 The go-ethereum Authors. SPDX-License-Identifier: LGPL-3.0-or-later
// https://www.gnu.org/licenses/lgpl-3.0.html
export function fastLzLen(input){
  const table=new Uint32Array(8192);
  const u24=i=>input[i] | input[i+1]<<8 | input[i+2]<<16;
  const slot=i=>Math.imul(2654435769,u24(i))>>>19;
  const literals=n=>n+Math.ceil(n/32);
  const limit=input.length-13;
  let anchor=0,size=0,i=2;
  while(i<limit-1){
    const key=slot(i),ref=table[key];
    table[key]=i;
    if(i-ref>8191 || u24(i)!==u24(ref)){
      i++;
      continue;
    }
    size+=literals(i-anchor);
    // The upstream comparison counts the first mismatch. The last four
    // bytes are reserved, and two dictionary updates follow each match.
    let length=0;
    do {
      length++;
    }while(i+3+length<input.length-4 && input[ref+2+length]===input[i+2+length]);
    const run=length-1;
    size+=3*Math.floor(run/262)+(run%262>=6?3:2);
    i+=length;
    table[slot(i)]=i;
    table[slot(i+1)]=i+1;
    i+=2;
    anchor=i;
  }
  return size+literals(input.length-anchor);
}

// Fjord uses the scaled byte count directly. L1 gas and wei round down
// independently. For the reserve, pass the all-literals FastLZ bound.
export function fjordCost(compressedBytes,price){
  const estimate=836500n*BigInt(compressedBytes)-42585600n;
  const scaled=estimate<100000000n?100000000n:estimate;
  return {l1:scaled*price/1000000000000n,l1GasUsed:scaled*16n/1000000n};
}

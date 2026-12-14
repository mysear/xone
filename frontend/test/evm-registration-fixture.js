import {createHash} from 'node:crypto';
import {fixtureRuntime} from './evm-wallet-rpc.js';
import {testEnvelopes,testPayer} from './evm-test-envelope.js';

// Fixed reference digests from ethers v5 serializeTransaction and keccak256.
export const hashes={
  'evm:8453':'0xc5e6415169cdbcd6ee970626a41560d27ada7906666b6843af468ca9d6df795c',
  'evm:43114':'0xe47be70d2eb13de3ab4aaa59e03202487e0636ed16ac2befd35bfe18541c6ad3'
};
const codeHash=createHash('sha256').update(Buffer.from(fixtureRuntime.slice(2),'hex')).digest('hex');
export function registrationFixture(chainKey='evm:8453'){
  const base=chainKey==='evm:8453';
  const quoteId='xo-'+'1'.repeat(64),bindingHash='2'.repeat(64),transactionHash=hashes[chainKey];
  const fees={gasLimit:'600000',maxFeePerGas:'7',maxPriorityFeePerGas:'5'};
  const owner=testPayer,to='0x'+'5'.repeat(40),recipient='0x'+'6'.repeat(40);
  const token=base?'0x4200000000000000000000000000000000000006':'0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7';
  const spent='9007199254740994',received='9007199254740997',minimum='9007199254740995';
  const fields=base?[0,1,0,owner,recipient,1,BigInt(spent)-1n,minimum]:[0,1,owner,recipient,spent,minimum];
  const data=(base?'0x16b28920':'0xd6b59be2')+[...fields,4102444799].map(n=>BigInt(n).toString(16).padStart(64,'0')).join('');
  const transaction={chain_key:chainKey,from:owner,to,data,value:'0'};
  const head=(base?'822105':'82a86a')+'090507830927c094'+to.slice(2)+'80';
  const payload=head+(base?'b90124':'b8e4')+data.slice(2)+'c0';
  const list=body=>'0x02f9'+(body.length/2).toString(16).padStart(4,'0')+body;
  const {signedTransaction,foreign}=testEnvelopes({...transaction,...fees,nonce:9,
    gas:fees.gasLimit,chainId:base?8453:43114},list(payload));
  const estimate={...fees,nonce:'9',unsignedTransaction:list(payload),baseFee:'1000000',priorityFee:'2500000'};
  const planHash='b'.repeat(64),blockHash='0x'+'c'.repeat(64);
  const result={quoteId,quoteKind:'EXACT_IN',bindingHash,planHash,transaction,
    executionBindingHash:'e'.repeat(64),costsHash:'8'.repeat(64),quoteViewId:'7'.repeat(64),routeSettlementHash:'a'.repeat(64),
    executionAdapterVersion:base?'xone-base-v3-split/1':'xone-lfj-single/1',
    snapshotRef:{block:{chain_key:chainKey,hash:blockHash,number_or_slot:1234,timestamp_ms:1700000000000}},authority:base?'FIXED_BLOCK_RPC':'LATEST_BLOCK_RPC',
    binding:{transaction,executor:{target:to,code_sha256:codeHash},binding_hash:bindingHash,plan_hash:planHash,
      allowance:{owner,token,spender:to,amount:spent},min_output:minimum,max_input:spent,exact_out:false},
    callerApproval:{owner,token,spender:to,requiredInput:spent,observedAllowance:spent,status:'SUFFICIENT',bindingHash},
    callerBalance:{owner,token,requiredInput:spent,observedBalance:spent,status:'SUFFICIENT'},
    executorFee:{amount:'0',recipient:null},deploymentVerified:true,requiresSignature:true,signed:false,
    submitted:false,ready:false,productionReady:false,verified:false,independentExecutionVerified:false};
  const simulation={spent,received,status:'SUCCEEDED',blockHash};
  const signedEnvelope={signatureVerified:true,templateMatched:true,transactionHash,bindingPersisted:true};
  if(base){
    result.baseSimulation=simulation;
    result.opFees={status:'ESTIMATED',authority:result.authority,estimate:{...estimate,gasUnits:'500000',
      baseFeePerGas:'2',priorityFeePerGas:'5',totalFee:'3500012',operatorFee:'2',l1DataFee:'10',
      nativeBalance:'9999999',nativeBalanceCoversEstimate:true}};
    Object.assign(signedEnvelope,{feeModel:'JOVIAN',feeStatus:'ESTIMATED',feeAuthority:result.authority,
      fees:{nativeBalanceCoversMaximum:true,depositHash:'0x'+'9'.repeat(64),cost:{
        model_version:'xone-op-chain-cost/1',effective_gas_price:'7',base_fee_to_vault:'1000000',
        priority_fee_to_beneficiary:'2500000',operator_gas_limit_reserve:'2',upfront_charge:'4200013',
        total_gas_refund:'700000',operator_gas_refund:'0',execution_gas_refund:'700000',
        execution_fee:'3500000',operator_fee:'2',l1_data_fee:'11',gross_charge:'3500013',maximum_funding:'4200013'}}});
  }else{
    result.snapshotRef.block.parent_hash='0x'+'d'.repeat(64);
    result.binding.expected_output=received;
    result.lfjSimulation={...simulation,quoteBlockHash:blockHash,scope:'SINGLE_RPC_PINNED_LATEST',
      latest:{number:1234,hash:blockHash,isSnapshot:true}};
    result.callerNativeBalance='9999999';
    result.lfjFees={...estimate,status:'ESTIMATED',totalFee:'3500000',maximumFunding:'4200000',nativeBalanceCoversMaximum:true};
    signedEnvelope.scope='LOCAL_TYPE_2_ENVELOPE';
  }
  const verified={...structuredClone(result),signedEnvelope};
  const common={chainKey,planHash,requestHash:'f'.repeat(64),quoteViewId:result.quoteViewId,
    consumedIn:spent,grossBuyAmount:received,minBuyAmount:minimum,refund:'0'};
  const route=(pool_id,amount_in)=>({path:{edges:[{pool_id}]},amount_in});
  const quote={...common,quoteId,kind:result.quoteKind,sellAmount:spent,executionBindingHash:result.executionBindingHash,
    snapshotRef:structuredClone(result.snapshotRef),routeSettlementHash:result.routeSettlementHash,validity:{expiresAtMs:4102444800000},
    routes:base?[route('0xd0b53d9277642d899df5c87a3966a349a798f224','1'),
      route('0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59',String(BigInt(spent)-1n))]:
      [route('0xd446eb1660f766d533beceef890df7a69d26f7d1',spent)],
    executionBinding:{...common,version:'xone-execution-binding/1',mode:result.quoteKind,caller:owner,recipient,
      sellToken:token,buyToken:base?'0x833589fcd6edb6e08f4c7c32d4f71b54bda02913':'0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e',
      expiresAtMs:4102444800000,costsHash:result.costsHash,maxSellAmount:null,executionSelectionHash:null}};
  return {result,verified,quote,chainKey,quoteId,fees,transactionHash,signedTransaction,foreign};
}

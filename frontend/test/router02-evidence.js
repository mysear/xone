// Synthetic worker measurements over the checked-in Router02 HTTP preparations.
// The separate evm-prepared-browser harness exercises the real worker.
import {createHash} from 'node:crypto';
import {hash} from './build-fixture.js';

const word=n=>BigInt(n).toString(16).padStart(64,'0');
const balance=account=>'0x70a08231'+word(account);

export function router02Evidence({prepared:p,quote:q},failure){
  const {fundingObservation:f,feeContext:fee,bindingHash}=p;
  const exactOut=q.kind==='EXACT_OUT',component=exactOut?p.component.preparation:p.component;
  const {buyToken,recipient}=q.executionBinding;
  const rolledBack=failure==='REVERT'||failure==='HALT';
  // A completed call can still diverge from the quoted amounts.
  const measured=value=>rolledBack?'0':failure==='MISMATCH'?String(BigInt(value)-1n):value;
  const debit=measured(q.consumedIn),credit=measured(q.grossBuyAmount);
  const balances={caller_sell_before:f.token_balance,caller_sell_after:String(BigInt(f.token_balance)-BigInt(debit)),
    recipient_buy_before:'0',recipient_buy_after:credit};
  const probe=(phase,target,calldata,amount)=>({phase,target,calldata,output:'0x'+word(amount),
    usage:{executions:1,gas_used:25000,input_bytes:(calldata.length-2)/2,instructions:100,reads:3,read_bytes:128}});
  const observations=[
    probe('caller_sell_before',f.sell_token,balance(f.caller),balances.caller_sell_before),
    probe('recipient_buy_before',buyToken,balance(recipient),balances.recipient_buy_before),
    probe('caller_allowance_before',f.sell_token,'0xdd62ed3e'+word(f.caller)+word(f.spender),f.allowance),
    probe('caller_sell_after',f.sell_token,balance(f.caller),balances.caller_sell_after),
    probe('recipient_buy_after',buyToken,balance(recipient),balances.recipient_buy_after)
  ];
  // Same next-block base fee and gas usage as the loopback worker captures.
  const nonce=Number(fee.nonce),base=226958867n;
  const gas=failure==='HALT'?Number(fee.gas_limit):failure==='REVERT'?49986:exactOut?104574:104566;
  const price=base+BigInt(fee.max_priority_fee_per_gas),charge=price*BigInt(gas),burn=base*BigInt(gas);
  const reserve=BigInt(fee.max_fee_per_gas)*BigInt(fee.gas_limit),coinbase='0x'+'6'.repeat(40);
  const authority='PROVIDED_LOCAL_STATE',chainFeeCompleteness='LOCAL_EVM_ONLY';
  const simulation={verified:false,matches_plan:!failure,authority,plan_validation:'BOUND_REVALIDATED',
    simulator_version:'provided-local-state/shanghai-v2',source_fixture_hash:hash('fixture'),receipt_hash:hash('receipt'),
    actual_input_consumed:debit,actual_buy_amount:credit,refund:'0',balances,observations,
    ...(exactOut?{unused_input_budget:String(BigInt(q.maxSellAmount)-BigInt(debit))}:{}),
    execution:{status:rolledBack?failure:'SUCCESS',gas_used:gas,gas_refunded:rolledBack?0:2800,
      halt_reason:failure==='HALT'?'OutOfGas(Basic)':null,post_state_digest:hash('post'),
      sender_nonce_before:nonce,sender_nonce_after:nonce+1,return_classification:rolledBack?'EMPTY':'ABI_UINT256_ARRAY_2',
      output:rolledBack?'0x':'0x'+[32,2,debit,credit].map(word).join('')},
    native_fees:{caller_before:f.native_balance,caller_after:String(BigInt(f.native_balance)-charge),
      coinbase_before:'0',coinbase_after:String(charge-burn),effective_gas_price:String(price),
      execution_fee:String(charge),base_fee_burned:String(burn),priority_fee_paid:String(charge-burn)},
    usage:{executions:6,gas_used:gas+125000,input_bytes:464,instructions:5300,reads:40,read_bytes:8192}};
  const preparedExecution={preparation_hash:component.preparation_hash,simulation,
    unsigned_transaction_hash:createHash('sha256').update(Buffer.from(p.unsignedTransaction.slice(2),'hex')).digest('hex'),
    ...(exactOut?{exact_out_preparation_hash:p.component.exact_out_preparation_hash}:{})};
  preparedExecution.commitment_hash=hash(preparedExecution);
  const costs={schemaVersion:1,modelVersion:'xone-evm-native-cost/1',chainKey:q.chainKey,bindingHash,authority,
    scope:'DECLARED_LOCAL_EVM_TRANSACTION',gasUnits:String(gas),gasNative:String(charge),nativeUnit:'EVM_NATIVE_ATOMS',
    balanceReconciliation:{status:'MATCHED',scope:'ZERO_VALUE_BOUND_ERC20_TRANSACTION',caller:f.caller,coinbase,sameAccount:false},
    gasPriceNativePerUnit:String(price),maxExecutionReserveNative:String(reserve),reserveHeadroomNative:String(reserve-charge),
    feeBreakdown:[{kind:'EVM_EXECUTION',amountNative:String(charge),parts:{
      baseFeeBurnedNative:String(burn),priorityFeeNative:String(charge-burn)}}],
    nativeKnownSubtotal:String(charge),nativeKnownSubtotalKind:'GROSS_EXECUTION_CHARGE',
    payerCostModelVersion:'source-bound-native-payer/1',payerNetNativeDebit:String(charge),priorityReturnedToPayerNative:'0',
    maximumFundingAdmission:'SOURCE_BALANCE_COVERS_BOUND_GAS_RESERVE',deductedFromQuoteOutput:false,chainFeeCompleteness,
    totalNativeEstimate:null,l1DataNative:null,approvalNative:'0',netBuyAmountEstimate:null,netSellAmountEstimate:null,
    missingComponents:['CHAIN_SPECIFIC_DATA_OR_OTHER_NATIVE_FEES','ADDITIONAL_APPROVAL_OR_FUNDING_OPERATIONS','TRUSTED_TOKEN_PRICE_CONVERSION'],
    unavailableReason:'COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE',
    nativeFunding:{scope:'DECLARED_ZERO_VALUE_EVM_OPERATIONS',payer:f.caller,bindingHash,sourceBalanceNative:f.native_balance,
      minimumOpeningBalanceNative:String(reserve),totalNetDebitNative:String(charge),additionalNativeRequired:'0'},
    callerApproval:{...p.callerApproval,authority}};
  return {quoteKind:q.kind,quoteId:q.quoteId,planHash:q.planHash,quoteViewId:q.quoteViewId,snapshotRef:q.snapshotRef,
    apiPreparationHash:p.preparationHash,rpcPreparationHash:p.rpcPreparation.rpc_preparation_hash,
    bindingHash,transaction:p.binding.transaction,executor:p.binding.executor,executionCoinbase:coinbase,
    executionBaseFee:String(base),workerHash:hash('worker'),bundleHash:hash('bundle'),
    transactionContext:{chain_id:Number(fee.chain_id),nonce,gas_limit:Number(fee.gas_limit),gas_price:fee.max_fee_per_gas,
      max_priority_fee_per_gas:fee.max_priority_fee_per_gas},
    verification:{success:!failure,level:'LOCAL_EVM_EXECUTED',verified:false},outcome:structuredClone(simulation),
    verified:false,authority,costs,preparedExecution,
    fees:{chainFeeCompleteness,evmGasUsed:gas,gasPriceWei:String(price),evmFeeWei:String(charge)}};
}

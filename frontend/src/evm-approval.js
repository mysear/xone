import {directV2PreparationMatches,directV2PreparationPool,evmPreparationMatches,
  evmPreparationPools,encodeTransactionTemplate,routerBalanceProofRequired} from './model.js?v=direct-v2-allowance';
import {request,preparedAccount,timedPreflight,wholeSecondExpiry,checkSigningHead,pinnedReader,
  runtimeDigest,rpcInteger,tokenQuantity,validHash,checkRouterCode,verifyRouterFunding,
  router02Dependencies} from './evm-wallet.js?v=direct-v2-allowance';
import {v3WireHash} from './keccak.js?v=v3-receipt';

const quantity=n=>'0x'+BigInt(n).toString(16);
const word=n=>BigInt(n).toString(16).padStart(64,'0');
const sameHeader=(a,b)=>['number','hash','parentHash','timestamp','stateRoot','baseFeePerGas']
  .every(key=>a[key]===b[key]);

function verify(ok){
  if(!ok) throw new Error('授权条件不一致，请重新取价并复查。');
}

async function inspect(provider,{prepared:p,quote:q,fields,chain,fees},before,check,expiresAtMs){
  const direct=p.executionAdapterVersion==='direct-v2/1';
  const matches=direct?directV2PreparationMatches:evmPreparationMatches;
  verify(p.ready===false && p.blockers.length===1 && p.blockers[0]==='EVM_APPROVAL_REQUIRED' &&
    await matches(p,q,fields,chain,fees));
  check();
  const {owner,token,spender,requiredInput,observedAllowance}=p.callerApproval;
  const {chainKey}=q,chainId=quantity(chainKey.slice(4));
  const pools=direct?[]:evmPreparationPools(q,chain);
  const meta=direct?directV2PreparationPool(q,chain).execution.directV2Router:pools[0].execution.evmRouter;
  const router=p.executionAdapterVersion==='uniswap-v2-router02/1.1.0-beta.0';
  let dependencies,hashHeader;
  let compare=sameHeader;
  if(router){
    verify(routerBalanceProofRequired(chainKey));
    dependencies=await router02Dependencies(p,q,pools);
    const {factory,factory_code_sha256}=meta.executor;
    verify(new Set([owner,spender,factory]).size===3 &&
      [owner,spender,factory].every(a=>!Object.hasOwn(dependencies,a)));
    dependencies[factory]=factory_code_sha256;
    const [{evmHeaderHash},{sameExecutionHeader}]=await Promise.all([
      import('./evm-block-roots.js'),import('./evm-block-transactions.js')
    ]);
    hashHeader=evmHeaderHash;
    compare=sameExecutionHeader;
    check();
  }
  // DirectV2 spends the quoted amount. Router02 and Pancake ExactOut can
  // consume up to the input limit, which the preparation checks separately.
  const required=BigInt(requiredInput),observed=BigInt(observedAllowance);
  verify(new Set([owner,token,spender]).size===3 && spender===meta.executor.target &&
    observed<required && required<(1n<<256n)-1n);
  // Never replace a live allowance. A reset consumes its own nonce and the
  // user must obtain a new quote showing zero before requesting the grant.
  const amount=observed===0n?requiredInput:'0';
  const transaction={chainId,from:owner,to:token,value:'0x0',data:'0x095ea7b3'+word(spender)+word(amount)};
  const snapshot=q.snapshotRef.block,height=BigInt(snapshot.number_or_slot),f=p.fundingObservation;
  const recorded=tag=>p.rpcObservations.find(r=>r.method==='eth_getBlockByNumber' && r.params[0]===tag).result;
  const genesis=direct?meta.genesisHash:recorded('0x0').hash;
  verify(height>0n && snapshot.chain_key===chainKey && [genesis,snapshot.hash,snapshot.parent_hash].every(validHash) &&
    snapshot.hash!==snapshot.parent_hash && snapshot.hash!==genesis);
  await preparedAccount(provider,transaction,check,expiresAtMs,true);
  const block=tag=>request(provider,'eth_getBlockByNumber',[tag,false]);
  const pending=()=>request(provider,'eth_getTransactionCount',[owner,'pending']);
  const references=()=>Promise.all([block('0x0'),block(quantity(height)),block('latest'),pending()]);
  const [origin,anchor,head,nonce]=await references();
  check();
  const number=rpcInteger(head.number),time=rpcInteger(head.timestamp);
  verify(origin.number==='0x0' && origin.hash===genesis && rpcInteger(nonce)===BigInt(f.pending_nonce) &&
    rpcInteger(anchor.number)===height && anchor.hash===snapshot.hash && anchor.parentHash===snapshot.parent_hash &&
    rpcInteger(anchor.timestamp)*1000n===BigInt(snapshot.timestamp_ms) && validHash(anchor.stateRoot) &&
    rpcInteger(anchor.baseFeePerGas,256)===BigInt(f.base_fee_per_gas) &&
    (direct || compare(anchor,recorded(quantity(height)))) &&
    [head.hash,head.parentHash,head.stateRoot].every(validHash) && head.hash!==head.parentHash && head.hash!==genesis &&
    number>=height && (number===height)===(head.hash===anchor.hash) && (number!==height || compare(anchor,head)) &&
    (number===height+1n)===(head.parentHash===anchor.hash) && time>=rpcInteger(anchor.timestamp) &&
    time*1000n<BigInt(expiresAtMs) && (q.validity.maxBlock==null || number<=BigInt(q.validity.maxBlock)) &&
    rpcInteger(head.baseFeePerGas,256)<=BigInt(fees.max_fee_per_gas));

  async function review(header){
    const pinned=pinnedReader(provider,header.hash);
    const read=data=>pinned('eth_call',{from:owner,to:token,data});
    const [account,count,native,funds,allowance,code,executor]=await Promise.all([
      pinned('eth_getCode',owner),pinned('eth_getTransactionCount',owner),pinned('eth_getBalance',owner),
      read('0x70a08231'+word(owner)),read('0xdd62ed3e'+word(owner)+word(spender)),
      pinned('eth_getCode',token),pinned('eth_getCode',spender)
    ]);
    check();
    const state={nonce:rpcInteger(count),balance:rpcInteger(native,256),
      sell:tokenQuantity(funds),allowance:tokenQuantity(allowance)};
    verify(account==='0x' && count===nonce && state.allowance===observed && state.sell>=required &&
      state.balance>=BigInt(p.maxNetworkFee) && await runtimeDigest(code)===meta.tokenCodeSha256[token] &&
      await runtimeDigest(executor)===meta.executor.code_sha256);
    if(header===anchor) verify(state.balance===BigInt(f.native_balance) && state.sell===BigInt(f.token_balance));
    if(direct){
      const {evmHeaderHash}=await import('./evm-block-roots.js');
      const {checkDirectTokenVersion,checkDirectFunding}=await import('./direct-v2-receipt.js?v=direct-v2-allowance');
      check();
      verify(evmHeaderHash(chainId,header)===header.hash);
      const hashes=new Map();
      for(const address of [token,fields.buyToken]){
        const runtime=address===token?code:await pinned('eth_getCode',address);
        verify(await runtimeDigest(runtime)===meta.tokenCodeSha256[address]);
        hashes.set(address,await checkDirectTokenVersion(chainId,address,runtime,header.stateRoot,pinned,check));
      }
      // The allowance slot belongs to the swap spender, not the token receiving approve.
      await checkDirectFunding({chainId,from:owner,to:spender},fields,meta,header.stateRoot,hashes,state,pinned,check);
    }else if(router){
      // A blocked preparation has no swap transaction. Bind the approved
      // spender, not the approval transaction's destination, to the proof.
      verify(hashHeader(chainId,header)===header.hash);
      const hashes=new Map([[token,v3WireHash(code)],[spender,v3WireHash(executor)]]);
      const [factory]=await Promise.all([
        pinned('eth_call',{from:owner,to:spender,data:'0xc45a0155'}),
        ...Object.entries(dependencies).filter(([address])=>address!==token)
          .map(([address,digest])=>checkRouterCode(pinned,address,digest,hashes))
      ]);
      check();
      verify(tokenQuantity(factory)===BigInt(meta.executor.factory));
      await verifyRouterFunding(pinned,header,q,{from:owner,to:spender},hashes,count,native,funds,allowance,check);
    }
    check();
  }
  await review(anchor);
  if(number!==height) await review(head);
  const result=await pinnedReader(provider,head.hash)('eth_call',{from:owner,to:token,value:'0x0',data:transaction.data});
  check();
  verify(tokenQuantity(result)===1n);
  const [network,quoted,latest,last]=await references();
  verify(network.number==='0x0' && network.hash===genesis && compare(anchor,quoted) &&
    compare(head,latest) && nonce===last);
  const prior=await checkSigningHead(provider,before,latest,check);
  if(router && prior) verify(hashHeader(chainId,prior)===prior.hash);
  await preparedAccount(provider,transaction,check,expiresAtMs);
  return {action:observed===0n?'APPROVE':'RESET',chainKey,owner,token,spender,amount,requiredInput,observedAllowance,
    quoteId:q.quoteId,quoteBlockHash:anchor.hash,preparationHash:p.preparationHash,bindingHash:p.bindingHash,
    executionAdapterVersion:p.executionAdapterVersion,blockHash:head.hash,blockNumber:String(number),expiresAtMs,
    transaction,signed:false,submitted:false};
}

// The wallet estimates its own fee and nonce. An approval is never a swap
// transaction, nor does a successful eth_call establish a mined allowance.
export async function reviewEvmApproval(provider,build,current,before=null){
  const original=encodeTransactionTemplate(build);
  const result=await timedPreflight(provider,inspect,[build,before],wholeSecondExpiry(build.quote),current);
  verify(encodeTransactionTemplate(build)===original);
  return result;
}

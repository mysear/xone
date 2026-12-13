//! Finalize simulated router and historical OP builds. A named trial is not
//! an assertion that its execution is the one selected by the public quote.
use super::{evm_approval::Requirement, local_simulation::Selection, now_ms, shared_candidates};
use serde_json::{json, Value};
use xone_domain::{err, hash, Amount, Result};
use xone_execution_plan::{v3_swap, Context};
use xone_simulation::evm_fixture::{
    restricted_v3_version, ARBITRUM_V3_SIMULATOR_VERSION, V3_SWAP_SIMULATOR_VERSION,
};

fn bad() -> xone_domain::Error {
    err("SIMULATION_FAILED")
}

fn amount(value: &Value) -> Result<Amount> {
    value.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())
}

pub(super) fn describe_v3(pool: &xone_domain::Pool, executor: &v3_swap::Executor) -> Result<Value> {
    let state = pool.v3.as_ref().ok_or_else(bad)?;
    Ok(json!({
        "target":executor.target, "codeSha256":executor.code_sha256,
        "factory":executor.factory, "factoryCodeSha256":executor.factory_code_sha256,
        "token0CodeSha256":executor.token_code_sha256.get(&pool.token0).ok_or_else(bad)?,
        "token1CodeSha256":executor.token_code_sha256.get(&pool.token1).ok_or_else(bad)?,
        "poolCodeSha256":state.code_sha256, "feeTier":pool.fee_numerator, "stateHash":hash(pool)?,
    }))
}

fn check_v3_quote(quote: &Value, bound: &v3_swap::BoundSwap) -> Result<()> {
    let limit = if bound.exact_out {
        "maxSellAmount"
    } else {
        "sellAmount"
    };
    let kind = if bound.exact_out {
        "EXACT_OUT"
    } else {
        "EXACT_IN"
    };
    if quote["verification"]["level"] != "INDICATIVE"
        || quote["kind"] != kind
        || quote["chainKey"] != bound.transaction.chain_key
        || !quote["executionSelectionHash"].is_null()
        || quote["consumedIn"] != json!(bound.quoted_input)
        || quote["grossBuyAmount"] != json!(bound.quoted_output)
        || quote[limit] != json!(bound.input_limit)
        || quote["minBuyAmount"] != json!(bound.min_output)
    {
        return Err(bad());
    }
    Ok(())
}

fn v3_limits(bound: &v3_swap::BoundSwap) -> Value {
    Value::Array(
        bound
            .legs
            .iter()
            .map(|leg| json!({"maxInput":leg.input_limit,"minOutput":leg.min_output}))
            .collect(),
    )
}

fn attach_v3_binding(build: &mut Value, bound: &v3_swap::BoundSwap) {
    build["executionAdapterVersion"] = "uniswap-v3-swap-router/2".into();
    build["legs"] = json!(bound.legs);
    build["codeDependencies"] = json!(bound.code_dependencies);
    build["productionReady"] = false.into();
    build["independentExecutionVerified"] = false.into();
}

// Reconcile the local worker with the exact ordered binding constructed before
// dispatch. A successful trial of another executor or a different split is not
// a template for the selected quote.
pub(super) fn attach_local_v3(
    build: &mut Value,
    evidence: &Value,
    quote: &Value,
    bound: &v3_swap::BoundSwap,
) -> Result<()> {
    check_v3_quote(quote, bound)?;
    let outcome = &evidence["outcome"];
    let version = &outcome["simulator_version"];
    let expected =
        restricted_v3_version(&bound.transaction.chain_key).unwrap_or(V3_SWAP_SIMULATOR_VERSION);
    if version != expected
        || evidence["authority"] != "PROVIDED_LOCAL_STATE"
        || evidence["verification"]["level"] != "LOCAL_EVM_EXECUTED"
        || evidence["verification"]["success"] != true
        || evidence["verified"] != false
        || outcome["execution"]["status"] != "SUCCESS"
        || outcome["matches_plan"] != true
        || outcome["actual_input_consumed"] != quote["consumedIn"]
        || outcome["actual_buy_amount"] != quote["grossBuyAmount"]
        || evidence["bindingHash"] != bound.binding_hash
        || evidence["transaction"] != json!(bound.transaction)
        || evidence["executor"] != json!(bound.executor)
        || evidence["routeLimits"] != v3_limits(bound)
        || amount(&evidence["costs"]["callerApproval"]["observedAllowance"])? < bound.input_limit
    {
        return Err(bad());
    }
    if version == ARBITRUM_V3_SIMULATOR_VERSION {
        super::arbitrum_fee::audited_debit(evidence)?;
    }
    for key in ["executor", "fees", "executionBaseFee", "executionCoinbase"] {
        build[key] = evidence[key].clone();
    }
    build["simulatorVersion"] = version.clone();
    attach_v3_binding(build, bound);
    Ok(())
}

fn check_v3_attributes(build: &Value, bound: &v3_swap::BoundSwap) -> Result<()> {
    use sha2::{Digest, Sha256};
    let mismatch = || err("OP_FEE_RESERVE_BINDING_MISMATCH");
    let env: xone_simulation::evm_fixture::ExecutionEnvironment =
        serde_json::from_value(build["executionEnvironment"].clone()).map_err(|_| mismatch())?;
    let calldata = build["rollupAttributesCalldata"]
        .as_str()
        .ok_or_else(mismatch)?;
    let bytes = xone_simulation::worker::historical_op_attributes(&env, calldata)
        .map_err(|_| mismatch())?;
    if bound.transaction.chain_key != format!("evm:{}", env.chain_id)
        || build["preSignatureFeeReserve"]["rollupAttributesSha256"]
            != hex::encode(Sha256::digest(&bytes))
    {
        return Err(mismatch());
    }
    Ok(())
}

pub(super) fn attach_op_v3(
    build: &mut Value,
    quote: &Value,
    bound: &v3_swap::BoundSwap,
) -> Result<()> {
    check_v3_quote(quote, bound)?;
    check_v3_attributes(build, bound)?;
    if !matches!(bound.transaction.chain_key.as_str(), "evm:10" | "evm:8453")
        || build["bindingHash"] != bound.binding_hash
        || build["transaction"] != json!(bound.transaction)
        || build["preSignatureFeeReserve"]["sourceBalanceCoversUpperBound"] != true
        || build["chainFeeCompleteness"] != "AWAITING_SIGNED_ENVELOPE"
        || quote["quality"]["orderedExecutionAvailable"] == false
    {
        return Err(err("OP_FEE_RESERVE_BINDING_MISMATCH"));
    }
    build["executor"] = json!(bound.executor);
    build["routeLimits"] = v3_limits(bound);
    attach_v3_binding(build, bound);
    Ok(())
}

// The OP worker and parent independently calculate charges from signed bytes.
// Only expose those measurements when they refer to this exact unsigned build.
pub(super) fn signed_op_v3_fees(
    build: &Value,
    replay: &Value,
    bound: &v3_swap::BoundSwap,
    transaction_hash: &Value,
) -> Result<Value> {
    check_v3_attributes(build, bound)?;
    let reserve = &build["preSignatureFeeReserve"];
    let costs = &replay["costs"];
    let source = &costs["sourceEvidence"];
    let outcome = &replay["outcome"];
    let allowance = &costs["callerApproval"]["observedAllowance"];
    let mut fees = replay["fees"].clone();
    if [
        "quoteId",
        "quoteViewId",
        "planHash",
        "snapshotRef",
        "quoteKind",
        "bindingHash",
        "bundleHash",
        "transaction",
        "transactionContext",
        "executor",
        "routeLimits",
    ]
    .iter()
    .any(|&key| build[key] != replay[key])
        || replay["verification"]["level"] != "LOCAL_SIGNED_HISTORICAL_OP_EXECUTED"
        || replay["verification"]["success"] != true
        || outcome["matches_plan"] != true
        || outcome["execution"]["status"] != "SUCCESS"
        || outcome["actual_input_consumed"] != json!(bound.quoted_input)
        || outcome["actual_buy_amount"] != json!(bound.quoted_output)
        || source["transactionHash"] != *transaction_hash
        || source["rollupAttributesSha256"] != reserve["rollupAttributesSha256"]
        || amount(allowance)? < bound.input_limit
        || amount(&fees["evmFeeWei"])? > amount(&reserve["maximumExecutionFeeNative"])?
        || amount(&fees["l1DataFeeWei"])? > amount(&reserve["maximumL1DataFeeNative"])?
        || amount(&fees["operatorFeeWei"])? > amount(&reserve["maximumOperatorFeeNative"])?
        || amount(&costs["maximumFundingNative"])? > amount(&reserve["maximumTotalFeeNative"])?
    {
        return Err(bad());
    }
    fees["maximumFundingNative"] = costs["maximumFundingNative"].clone();
    fees["observedAllowance"] = allowance.clone();
    fees["signedEnvelopeSha256"] = source["signedEnvelopeSha256"].clone();
    fees["rollupAttributesSha256"] = source["rollupAttributesSha256"].clone();
    Ok(fees)
}

// All three shared executors encode their debit ceiling in calldata.
// A candidate can have a different ceiling from its ordered basis plan.
fn shared_limits<'a>(
    quote: &'a Value,
    build: &Value,
    context: &Context,
    selected: bool,
) -> Result<(&'a Value, Amount)> {
    let exact_out = quote["kind"] == "EXACT_OUT";
    let fields = [
        (
            "sharedPrefix",
            "sharedPrefixCandidateHash",
            "e433d66a",
            1,
            2,
        ),
        (
            "sharedSuffix",
            "sharedSuffixCandidateHash",
            if exact_out { "312028a8" } else { "5dcfea7f" },
            0,
            1,
        ),
        ("sharedDag", "sharedDagCandidateHash", "6dce4fca", 1, 4),
    ];
    let mut matches = fields
        .into_iter()
        .filter(|(_, field, ..)| build.get(*field).is_some());
    let (flow, field, selector, recipient, limit) = matches.next().ok_or_else(bad)?;
    let digest = build[field].as_str().ok_or_else(bad)?;
    let row = shared_candidates::find_evidence(&quote["quality"], flow, digest).ok_or_else(bad)?;
    let candidate = &row["candidate"];
    let data = build["transaction"]["data"]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .and_then(|s| s.strip_prefix(selector))
        .ok_or_else(bad)?;
    let word = |n: usize| data.get(n * 64..(n + 1) * 64).ok_or_else(bad);
    let number = |n| Amount::from_be_bytes(&hex::decode(word(n)?).map_err(|_| bad())?);
    let address = |s: &str| format!("{:0>64}", s.trim_start_matches("0x"));
    let maximum = number(limit)?;
    let minimum = number(limit + 1)?;
    if matches.next().is_some()
        || row["basisPlanHash"] != build["sharedBasisPlanHash"]
        || word(recipient)? != address(&context.recipient)
        || (recipient == 1 && word(0)? != format!("{:064x}", u8::from(exact_out)))
        || (limit == 4
            && (word(2)? != address(&context.sell_token)
                || word(3)? != address(&context.buy_token)))
        || word(limit + 2)? != format!("{:064x}", context.deadline_ms / 1000)
        || amount(&candidate["sellAmount"])? > maximum
        || amount(&candidate["buyAmount"])? < minimum
        || (exact_out
            && (candidate["buyAmount"] != json!(minimum)
                || maximum > amount(&quote["inputBudget"])?))
        || (!exact_out && candidate["sellAmount"] != json!(maximum))
    {
        return Err(bad());
    }
    if let Some(selection) = build.get("executionSelectionHash") {
        let mut choice = quote["quality"]["costRanking"]["executionSelection"].clone();
        if choice
            .as_object_mut()
            .and_then(|o| o.remove("selectionHash"))
            .as_ref()
            != Some(selection)
            || *selection != hash(&choice)?
            || choice["basisPlanHash"] != quote["planHash"]
            || choice["sharedBasisPlanHash"] != row["basisPlanHash"]
            || choice["candidateHash"] != digest
            || choice["bindingHash"] != build["bindingHash"]
            || choice["steps"] != candidate["steps"]
            || choice["maxSellAmount"] != json!(maximum)
            || choice["minBuyAmount"] != json!(minimum)
        {
            return Err(err("EXECUTION_SELECTION_HASH_MISMATCH"));
        }
    }
    if selected
        && (candidate["sellAmount"] != quote["consumedIn"]
            || candidate["buyAmount"] != quote["grossBuyAmount"]
            || quote["minBuyAmount"] != json!(minimum)
            || (exact_out && quote["maxSellAmount"] != json!(maximum)))
    {
        return Err(bad());
    }
    Ok((&candidate["sellAmount"], maximum))
}

fn check_op(build: &Value, quote: &Value) -> Result<()> {
    let rpc = &build["rpcTransaction"];
    let tx = &build["transaction"];
    let reserve = &build["preSignatureFeeReserve"];
    let anchor = &build["sourceAnchor"];
    let block = &quote["snapshotRef"]["block"];
    let context: xone_simulation::evm_fixture::TransactionContext =
        serde_json::from_value(build["transactionContext"].clone()).map_err(|_| bad())?;
    let mut expected = json!({"from":tx["from"], "to":tx["to"], "data":tx["data"],"value":"0x0",
        "chainId":format!("0x{:x}",context.chain_id),"nonce":format!("0x{:x}",context.nonce),
        "gas":format!("0x{:x}",context.gas_limit)});
    if let Some(tip) = context.max_priority_fee_per_gas {
        expected["type"] = "0x2".into();
        expected["maxFeePerGas"] = format!("0x{:x}", context.gas_price.0).into();
        expected["maxPriorityFeePerGas"] = format!("0x{:x}", tip.0).into();
        expected["accessList"] = json!([]);
    } else {
        expected["type"] = "0x0".into();
        expected["gasPrice"] = format!("0x{:x}", context.gas_price.0).into();
    }
    if *rpc != expected
        || reserve["bindingHash"] != build["bindingHash"]
        || reserve["transactionTemplateHash"] != hash(rpc)?
        || anchor["chain_key"] != block["chain_key"]
        || anchor["block_hash"] != block["hash"]
        || anchor["block_number"] != block["number_or_slot"]
    {
        return Err(err("OP_FEE_RESERVE_BINDING_MISMATCH"));
    }
    Ok(())
}

pub(super) fn finish(
    cached: &Selection,
    build: &mut Value,
    simulation: Option<&Value>,
    explicit_candidate: bool,
) -> Result<()> {
    let quote = cached.response();
    let context = cached.context();
    let tx = &build["transaction"];
    let tx_context = &build["transactionContext"];
    let binding = build["bindingHash"].as_str().ok_or_else(bad)?;
    let selected =
        !explicit_candidate && build["executionSelectionHash"] == quote["executionSelectionHash"];
    if build["quoteId"] != quote["quoteId"]
        || build["quoteViewId"] != quote["quoteViewId"]
        || build["planHash"] != quote["planHash"]
        || tx["from"] != context.caller
        || tx["chain_key"] != context.chain_key
        || tx["value"] != "0"
        || format!("evm:{}", tx_context["chain_id"].as_u64().ok_or_else(bad)?) != context.chain_key
        || (!selected && !explicit_candidate && build["executionSelectionHash"].is_null())
    {
        return Err(bad());
    }
    let transaction_commitment = hash(&(tx, tx_context))?;
    let (expected, maximum) = if explicit_candidate || build.get("executionSelectionHash").is_some()
    {
        shared_limits(quote, build, context, selected)?
    } else {
        (
            &quote["consumedIn"],
            amount(if quote["kind"] == "EXACT_OUT" {
                &quote["maxSellAmount"]
            } else {
                &quote["sellAmount"]
            })?,
        )
    };
    let mut requirement = Requirement {
        owner: context.caller.clone(),
        token: context.sell_token.clone(),
        spender: tx["to"].as_str().ok_or_else(bad)?.into(),
        input: amount(expected)?,
    };
    if requirement.input > maximum {
        return Err(bad());
    }
    let allowance = if let Some(replay) = simulation {
        let approval = &replay["costs"]["callerApproval"];
        let observed = amount(&approval["observedAllowance"])?;
        if replay["snapshotRef"] != quote["snapshotRef"]
            || replay["quoteKind"] != quote["kind"]
            || replay["costs"]["bindingHash"] != binding
            || replay["outcome"]["actual_input_consumed"] != *expected
            || *approval != requirement.disclose(Some(&observed), binding, "PROVIDED_LOCAL_STATE")
            || observed < requirement.input
        {
            return Err(bad());
        }
        Some(observed)
    } else {
        check_op(build, quote)?;
        None
    };
    if selected && quote["verification"]["level"] == "VERIFIED" {
        let stored = cached.quote_verification_evidence().ok_or_else(bad)?;
        if stored["transactionCommitment"] != transaction_commitment
            || build["quoteVerificationEvidenceId"] != hash(stored)?
            || build["independentExecutionVerified"] != true
        {
            return Err(bad());
        }
    }
    // The simulated approval covers the historical debit. A later execution
    // may spend up to the encoded limit, so report that coverage separately.
    requirement.input = maximum;
    let mut approval = requirement.disclose(
        allowance.as_ref(),
        binding,
        if simulation.is_some() {
            "PROVIDED_LOCAL_STATE"
        } else {
            "QUOTE_PLAN"
        },
    );
    approval["scope"] = "CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT".into();
    build["approvalForMaximumInput"] = approval;
    build["transactionCommitment"] = transaction_commitment.into();
    build["quoteKind"] = quote["kind"].clone();
    build["snapshotRef"] = quote["snapshotRef"].clone();
    build["expiresAtMs"] = context.deadline_ms.into();
    if selected {
        build["executionScope"] = "SELECTED_QUOTE".into();
        build["executionBindingHash"] = quote["executionBindingHash"].clone();
        build["costsHash"] = quote["executionBinding"]["costsHash"].clone();
    } else {
        build["executionScope"] = "EXPLICIT_SHARED_CANDIDATE".into();
    }
    build["buildHash"] = hash(build)?.into();
    check_fresh(cached)
}

pub(super) fn check_fresh(cached: &Selection) -> Result<()> {
    let now = now_ms();
    if cached.expires() <= now || cached.context().deadline_ms / 1000 <= now / 1000 {
        return Err(err("QUOTE_EXPIRED"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v3_case(exact_out: bool, chain: &str) -> (v3_swap::BoundSwap, Value) {
        let maximum = if exact_out { "101" } else { "100" };
        let minimum = if exact_out { "40" } else { "39" };
        let leg = v3_swap::Leg {
            hops: vec![v3_swap::Hop {
                pool_id: "pool".into(),
                zero_for_one: true,
                state_hash: "state".into(),
            }],
            input_limit: maximum.parse().unwrap(),
            min_output: minimum.parse().unwrap(),
            quoted_input: "100".parse().unwrap(),
            quoted_output: "40".parse().unwrap(),
        };
        let bound = v3_swap::BoundSwap {
            transaction: xone_execution_plan::Transaction {
                chain_key: chain.into(),
                from: "caller".into(),
                to: "router".into(),
                data: "0x1234".into(),
                value: Amount::zero(),
            },
            executor: v3_swap::Executor {
                target: "router".into(),
                code_sha256: "router-code".into(),
                factory: "factory".into(),
                factory_code_sha256: "factory-code".into(),
                token_code_sha256: Default::default(),
            },
            code_dependencies: Default::default(),
            input_limit: leg.input_limit.clone(),
            min_output: leg.min_output.clone(),
            quoted_input: leg.quoted_input.clone(),
            quoted_output: leg.quoted_output.clone(),
            legs: vec![leg],
            exact_out,
            binding_hash: "binding".into(),
        };
        let kind = if exact_out { "EXACT_OUT" } else { "EXACT_IN" };
        let quote = json!({
            "kind":kind,"chainKey":chain,"verification":{"level":"INDICATIVE"},
            "sellAmount":"100","maxSellAmount":maximum,"minBuyAmount":minimum,
            "consumedIn":"100","grossBuyAmount":"40"
        });
        (bound, quote)
    }

    #[test]
    fn local_v3_requires_selected_binding_and_full_allowance() {
        for exact_out in [false, true] {
            let (bound, quote) = v3_case(exact_out, "evm:1");
            let maximum = &bound.input_limit;
            let minimum = &bound.min_output;
            let evidence = json!({
                "authority":"PROVIDED_LOCAL_STATE","verified":false,
                "verification":{"level":"LOCAL_EVM_EXECUTED","success":true},
                "outcome":{"simulator_version":V3_SWAP_SIMULATOR_VERSION,
                    "execution":{"status":"SUCCESS"},"matches_plan":true,
                    "actual_input_consumed":"100","actual_buy_amount":"40"},
                "bindingHash":"binding","transaction":bound.transaction,"executor":bound.executor,
                "routeLimits":[{"maxInput":maximum,"minOutput":minimum}],
                "costs":{"callerApproval":{"observedAllowance":maximum}}
            });
            let mut build = json!({});
            attach_local_v3(&mut build, &evidence, &quote, &bound).unwrap();
            assert_eq!(build["legs"], json!(bound.legs));
            assert_eq!(build["productionReady"], false);
            assert_eq!(build["independentExecutionVerified"], false);
            for (path, replacement) in [
                ("/transaction/data", "0x5678"),
                ("/executor/target", "other"),
                ("/bindingHash", "other"),
                ("/routeLimits/0/minOutput", "1"),
                ("/outcome/actual_buy_amount", "41"),
                ("/outcome/simulator_version", ARBITRUM_V3_SIMULATOR_VERSION),
                (
                    "/costs/callerApproval/observedAllowance",
                    if exact_out { "100" } else { "99" },
                ),
            ] {
                let mut changed = evidence.clone();
                *changed.pointer_mut(path).unwrap() = replacement.into();
                assert!(
                    attach_local_v3(&mut build, &changed, &quote, &bound).is_err(),
                    "{path}"
                );
            }
            let mut changed = quote.clone();
            changed["verification"]["level"] = "VERIFIED".into();
            assert!(attach_local_v3(&mut build, &evidence, &changed, &bound).is_err());
            let mut changed = quote;
            changed["executionSelectionHash"] = "selected".into();
            assert!(attach_local_v3(&mut build, &evidence, &changed, &bound).is_err());
        }
    }

    #[test]
    fn op_v3_requires_funding_and_a_matching_signed_replay_within_reserve() {
        use sha2::{Digest, Sha256};
        let mut attributes = [0u8; 176];
        attributes[..4].copy_from_slice(&[0x09, 0x89, 0x99, 0xbe]);
        attributes[7] = 1;
        let digest = hex::encode(Sha256::digest(attributes));
        for chain in ["evm:10", "evm:8453"] {
            for exact_out in [false, true] {
                let (bound, quote) = v3_case(exact_out, chain);
                let mut build = json!({
                    "transaction":bound.transaction,"bindingHash":bound.binding_hash,
                    "executionEnvironment":{"chain_id":chain[4..].parse::<u64>().unwrap(),
                        "fork":"op-isthmus","timestamp":1750000000,"block_number":123,
                        "block_hash":"block","parent_hash":"parent","gas_limit":30000000,
                        "base_fee":"1","coinbase":"beneficiary","prevrandao":"random"},
                    "rollupAttributesCalldata":format!("0x{}",hex::encode(attributes)),
                    "chainFeeCompleteness":"AWAITING_SIGNED_ENVELOPE",
                    "preSignatureFeeReserve":{"sourceBalanceCoversUpperBound":false,
                        "maximumExecutionFeeNative":"50","maximumL1DataFeeNative":"20",
                        "maximumOperatorFeeNative":"3","maximumTotalFeeNative":"73",
                        "rollupAttributesSha256":digest}
                });
                assert!(attach_op_v3(&mut build, &quote, &bound).is_err());
                build["preSignatureFeeReserve"]["sourceBalanceCoversUpperBound"] = true.into();
                attach_op_v3(&mut build, &quote, &bound).unwrap();
                assert!(build.get("costs").is_none());
                assert_eq!(build["independentExecutionVerified"], false);
                let signed = json!("tx");
                let mut replay = build.clone();
                replay["verification"] =
                    json!({"level":"LOCAL_SIGNED_HISTORICAL_OP_EXECUTED","success":true});
                replay["outcome"] = json!({"execution":{"status":"SUCCESS"},"matches_plan":true,
                    "actual_input_consumed":"100","actual_buy_amount":"40"});
                replay["fees"] = json!({"evmFeeWei":"48","l1DataFeeWei":"19","operatorFeeWei":"2"});
                replay["costs"] = json!({"maximumFundingNative":"72",
                    "callerApproval":{"observedAllowance":bound.input_limit},
                    "sourceEvidence":{"transactionHash":signed,"rollupAttributesSha256":digest,
                        "signedEnvelopeSha256":"envelope"}});
                let fees = signed_op_v3_fees(&build, &replay, &bound, &signed).unwrap();
                assert_eq!(fees["maximumFundingNative"], "72");
                assert_eq!(fees["signedEnvelopeSha256"], "envelope");
                let mut altered = attributes;
                altered[7] = 2;
                for calldata in [
                    Value::Null,
                    json!(format!("0x{}", hex::encode(altered))),
                    json!(format!("0x{}", hex::encode_upper(attributes))),
                    json!(format!("0x{}", hex::encode(&attributes[..164]))),
                ] {
                    let mut changed = build.clone();
                    changed["rollupAttributesCalldata"] = calldata;
                    assert!(attach_op_v3(&mut changed, &quote, &bound).is_err());
                    assert!(signed_op_v3_fees(&changed, &replay, &bound, &signed).is_err());
                }
                for (path, replacement) in [
                    ("/transaction/data", "0xffff"),
                    ("/costs/sourceEvidence/transactionHash", "different"),
                    ("/costs/sourceEvidence/rollupAttributesSha256", "different"),
                    (
                        "/costs/callerApproval/observedAllowance",
                        if exact_out { "100" } else { "99" },
                    ),
                    ("/fees/evmFeeWei", "51"),
                    ("/fees/l1DataFeeWei", "21"),
                    ("/fees/operatorFeeWei", "4"),
                    ("/costs/maximumFundingNative", "74"),
                    ("/outcome/actual_input_consumed", "99"),
                    ("/outcome/execution/status", "REVERT"),
                ] {
                    let mut changed = replay.clone();
                    *changed.pointer_mut(path).unwrap() = replacement.into();
                    assert!(
                        signed_op_v3_fees(&build, &changed, &bound, &signed).is_err(),
                        "{path}"
                    );
                }
            }
        }
    }

    #[test]
    fn shared_prefix_checks_selected_limit_recipient_and_deadline() {
        let context = Context {
            chain_key: "evm:1".into(),
            caller: "caller".into(),
            recipient: "0xabc".into(),
            sell_token: "sell".into(),
            buy_token: "buy".into(),
            deadline_ms: 12345,
            slippage_bps: 100,
        };
        let row = json!({"candidateHash":"h","basisPlanHash":"basis","candidate":{"sellAmount":"100","buyAmount":"40","steps":[1,2]}});
        let mut choice = json!({"basisPlanHash":"plan","sharedBasisPlanHash":"basis","candidateHash":"h",
            "bindingHash":"binding","steps":[1,2],"maxSellAmount":"101","minBuyAmount":"40"});
        choice["selectionHash"] = hash(&choice).unwrap().into();
        let quote = json!({"kind":"EXACT_OUT","planHash":"plan","inputBudget":"150","maxSellAmount":"101","minBuyAmount":"40",
            "consumedIn":"100","grossBuyAmount":"40","quality":{"sharedPrefix":row,"costRanking":{"executionSelection":choice}}});
        let data = |words: [u64; 5]| {
            format!(
                "0xe433d66a{}",
                words
                    .iter()
                    .map(|v| format!("{v:064x}"))
                    .collect::<String>()
            )
        };
        let words = [1, 0xabc, 101, 40, 12];
        let build = json!({"transaction":{"data":data(words)},"sharedBasisPlanHash":"basis","bindingHash":"binding",
            "sharedPrefixCandidateHash":"h","executionSelectionHash":choice["selectionHash"]});
        assert_eq!(
            shared_limits(&quote, &build, &context, true)
                .unwrap()
                .1
                .to_string(),
            "101"
        );
        for i in 0..words.len() {
            let mut changed = words;
            changed[i] += 1;
            let mut tx = build.clone();
            tx["transaction"]["data"] = data(changed).into();
            assert!(shared_limits(&quote, &tx, &context, true).is_err());
        }
        let mut alternate = quote;
        alternate["maxSellAmount"] = "140".into();
        assert!(shared_limits(&alternate, &build, &context, true).is_err());
        assert!(shared_limits(&alternate, &build, &context, false).is_ok());
    }

    #[test]
    fn op_template_rejects_rehashed_rpc_context_changes() {
        let quote = json!({"snapshotRef":{"block":{"hash":"source","chain_key":"evm:10","number_or_slot":123}}});
        let rpc = json!({"from":"owner","to":"router","data":"0x1234","gas":"0x5208","value":"0x0",
            "chainId":"0xa","nonce":"0x1","gasPrice":"0x2","type":"0x0"});
        let build = json!({"bindingHash":"binding","transaction":{"from":"owner","to":"router","data":"0x1234"},
            "transactionContext":{"chain_id":10,"nonce":1,"gas_limit":21000,"gas_price":"2"},
            "rpcTransaction":rpc,"sourceAnchor":{"chain_key":"evm:10","block_number":123,"block_hash":"source"},
            "preSignatureFeeReserve":{"bindingHash":"binding","transactionTemplateHash":hash(&rpc).unwrap()}});
        check_op(&build, &quote).unwrap();
        for key in [
            "chainId", "nonce", "gas", "gasPrice", "from", "to", "data", "value", "type",
        ] {
            let mut bad = build.clone();
            bad["rpcTransaction"][key] = "0xff".into();
            bad["preSignatureFeeReserve"]["transactionTemplateHash"] =
                hash(&bad["rpcTransaction"]).unwrap().into();
            assert!(check_op(&bad, &quote).is_err());
        }
    }
}

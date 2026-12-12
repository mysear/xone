//! Finalize simulated router and historical OP builds. A named trial is not
//! an assertion that its execution is the one selected by the public quote.
use super::{evm_approval::Requirement, local_simulation::Selection, now_ms, shared_candidates};
use serde_json::{json, Value};
use xone_domain::{err, hash, Amount, Result};
use xone_execution_plan::Context;

fn bad() -> xone_domain::Error {
    err("SIMULATION_FAILED")
}

fn amount(value: &Value) -> Result<Amount> {
    value.as_str().ok_or_else(bad)?.parse().map_err(|_| bad())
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
    let now = now_ms();
    if cached.expires() <= now || context.deadline_ms / 1000 <= now / 1000 {
        return Err(err("QUOTE_EXPIRED"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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

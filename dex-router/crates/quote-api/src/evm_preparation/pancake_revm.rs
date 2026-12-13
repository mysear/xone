//! Compare the original quote plan with the signed Ganache transaction in a
//! separate engine. Only the pre-state enters REVM, never the expected deltas.
use super::{local_simulation::Selection, pancake_v3};
use alloy_primitives::keccak256;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use xone_domain::{hash, Amount};
use xone_simulation::{
    evm_fixture::{
        simulate_pancake_v3, DataAuthority, EvmStatus, FixtureAccount, FixtureState,
        SimulationBudget, SimulationOutcome, TransactionContext,
    },
    worker::WorkerPreparation,
};

const BUDGET: SimulationBudget = SimulationBudget {
    max_fixture_json_bytes: 2 << 20,
    max_accounts: 32,
    max_storage_slots: 2048,
    max_code_bytes: 256 << 10,
    max_image_bytes: 2 << 20,
    max_reads: 20_000,
    max_read_bytes: 8 << 20,
    max_instructions: 2_000_000,
    max_input_bytes: 4096,
    max_total_input_bytes: 64 << 10,
    max_transaction_gas: 500_000,
    probe_gas_limit: 200_000,
    max_total_gas: 10_000_000,
    max_memory_bytes: 8 << 20,
    max_output_bytes: 64 << 10,
};

pub(super) fn check(
    selections: &[Selection],
    tokens: &BTreeMap<String, String>,
    cases: &[Value],
    report: &Value,
) {
    assert_eq!(selections.len(), cases.len());
    let mut rejected = 0;
    let mut evidence = Vec::new();
    for (i, selected) in selections.iter().enumerate() {
        let bound = match selected {
            Selection::ExactIn(c) => pancake_v3::bind_exact_in(&c.plan, &c.view.pools, tokens),
            Selection::ExactOut(c) => pancake_v3::bind_exact_out(&c.plan, &c.view.pools, tokens),
        }
        .unwrap();
        let prepared = &cases[i]["prepared"];
        assert!(bound.public_binding().unwrap() == prepared["binding"]);
        let input = WorkerPreparation {
            funding: serde_json::from_value(prepared["fundingObservation"].clone()).unwrap(),
            fees: serde_json::from_value(prepared["feeContext"].clone()).unwrap(),
            component: prepared["component"].clone(),
        };
        let tx = input.transaction_context();
        let row = &report["results"][i];
        let fixture: FixtureState = serde_json::from_value(row["fixture"].clone()).unwrap();
        let anchor = prepared["rpcObservations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| {
                item["method"] == "eth_getBlockByNumber"
                    && item["result"]["hash"] == bound.snapshot().block.hash
            })
            .unwrap();
        assert!(json!(fixture.state_anchor.state_root) == anchor["result"]["stateRoot"]);
        assert!(json!(input.funding.allowance) == row["mined"]["before"]["allowance"]);
        assert_eq!(
            fixture.state_anchor.base_fee_per_gas.as_ref(),
            Some(&input.funding.base_fee_per_gas)
        );
        let out = simulate_pancake_v3(&bound, &fixture, &tx, &BUDGET, Default::default()).unwrap();
        assert!(out.matches_plan && !out.verified && out.signed_transaction_hash.is_none());
        assert_eq!(out.authority, DataAuthority::ProvidedLocalState);
        assert_eq!(out.source_fixture_hash, hash(&fixture).unwrap());
        assert_eq!(out.balances.caller_sell_before, input.funding.token_balance);
        assert_eq!(
            out.native_fees.as_ref().unwrap().caller_before,
            input.funding.native_balance
        );
        assert_eq!(
            out.execution.sender_nonce_before,
            input.funding.pending_nonce
        );
        assert_eq!(
            out.execution.output,
            format!(
                "0x{}",
                hex::encode(bound.quoted_result().to_be_bytes().unwrap())
            )
        );
        compare(&out, row, bound.exact_out());
        let negatives = controls(&bound, &fixture, &tx);
        rejected += negatives;
        evidence.push(json!({
            "transactionHash":cases[i]["transactionHash"], "quoteId":prepared["quoteId"],
            "preparationHash":prepared["preparationHash"], "bindingHash":bound.binding_hash(),
            "kind":prepared["quoteKind"], "sellToken":bound.context().sell_token,
            "authority":out.authority, "verified":out.verified, "matchesPlan":out.matches_plan,
            "simulatorVersion":out.simulator_version, "sourceFixtureHash":out.source_fixture_hash,
            "receiptHash":out.receipt_hash, "execution":out.execution, "balances":out.balances,
            "nativeFees":out.native_fees, "consumedIn":out.actual_input_consumed,
            "received":out.actual_buy_amount, "refund":out.refund, "unusedInputBudget":out.unused_input_budget,
            "rejectedControls":negatives
        }));
    }
    if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
        let path = std::path::Path::new(&dir).join("pancake-revm.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &evidence).unwrap();
    }
    eprintln!("Pancake REVM matched 4 swaps, logs, gas, fees and balance pairs; rejected {rejected} controls");
}

pub(super) fn compare(out: &SimulationOutcome, row: &Value, exact_out: bool) {
    compare_settlement(out, row, exact_out);
    assert!(out.execution.gas_used.to_string() == row["gasUsed"]);
    let fees = out.native_fees.as_ref().unwrap();
    assert!(json!(fees.execution_fee) == row["fee"]);
    assert!(json!(fees.caller_after) == row["mined"]["after"]["native"]);
}

pub(super) fn compare_settlement(out: &SimulationOutcome, row: &Value, exact_out: bool) {
    let mined = &row["mined"];
    let before = &mined["before"];
    let after = &mined["after"];
    let receipt = &mined["receipt"];
    let logs: Vec<_> = receipt["logs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| json!({"address":l["address"],"topics":l["topics"],"data":l["data"]}))
        .collect();
    let exec = &out.execution;
    assert_eq!(exec.status, EvmStatus::Success);
    assert_eq!(exec.logs_hash, Some(hash(&logs).unwrap()));
    assert!(exec.sender_nonce_before.to_string() == before["nonce"]);
    assert!(exec.sender_nonce_after.to_string() == after["nonce"]);
    let fees = out.native_fees.as_ref().unwrap();
    assert!(json!(fees.caller_before) == before["native"]);
    assert!(json!(out.actual_input_consumed) == row["spent"]);
    assert!(json!(out.actual_buy_amount) == row["received"]);
    assert!(json!(out.balances.caller_sell_before) == before["sell"]);
    assert!(json!(out.balances.caller_sell_after) == after["sell"]);
    assert!(json!(out.balances.recipient_buy_before) == before["buy"]);
    assert!(json!(out.balances.recipient_buy_after) == after["buy"]);
    assert_eq!(out.refund, Amount::zero());
    assert_eq!(out.unused_input_budget.is_some(), exact_out);
    if exact_out {
        assert!(json!(out.unused_input_budget) == row["remaining"]);
    }
}

fn account<'a>(fixture: &'a mut FixtureState, address: &str) -> &'a mut FixtureAccount {
    fixture
        .accounts
        .iter_mut()
        .find(|a| a.address == address)
        .unwrap()
}

// The isolated Solidity ledger declares balanceOf at slot 0 and allowance
// at slot 1. Compute its keys here independently of the Ganache harness.
fn mapping(address: &str, slot: [u8; 32]) -> [u8; 32] {
    let mut bytes = [0; 64];
    hex::decode_to_slice(&address[2..], &mut bytes[12..32]).unwrap();
    bytes[32..].copy_from_slice(&slot);
    keccak256(bytes).into()
}

pub(super) fn worker_controls(request: &xone_simulation::worker::WorkerRequest) {
    use xone_simulation::evm_fixture::SimulationErrorCode::SimulationBindingMismatch;
    let mut changed = request.clone();
    changed.allowed_targets.clear();
    assert!(changed.check_pancake_binding().is_err());
    let mut changed = request.clone();
    changed.prepared = None;
    assert!(changed.check_pancake_binding().is_err());
    let reject = |changed: &xone_simulation::worker::WorkerRequest| {
        let error = changed
            .simulate_prepared_pancake_v3(Default::default())
            .unwrap()
            .expect_err("modified preparation");
        assert_eq!(error.code, SimulationBindingMismatch);
    };
    let mut changed = request.clone();
    changed.prepared.as_mut().unwrap().funding.token_balance = Amount::zero();
    reject(&changed);
    let mut changed = request.clone();
    changed.prepared.as_mut().unwrap().component["unsigned_transaction"] = "0x02".into();
    reject(&changed);

    // This alternative allowance still covers the swap. It must nevertheless
    // match the exact observation bound into the preparation.
    let mut changed = request.clone();
    let input = &request.prepared.as_ref().unwrap().funding;
    let mut one = [0; 32];
    one[31] = 1;
    let key = mapping(&input.spender, mapping(&input.caller, one));
    let token = account(&mut changed.fixture, &input.sell_token);
    let allowance = token
        .storage
        .iter_mut()
        .find(|s| s.slot == format!("0x{}", hex::encode(key)))
        .unwrap();
    assert_eq!(allowance.value, format!("0x{:064x}", input.allowance.0));
    allowance.value = format!("0x{:064x}", &input.allowance.0 + 1u32);
    reject(&changed);
}

fn controls(
    bound: &pancake_v3::BoundSwap<'_>,
    fixture: &FixtureState,
    tx: &TransactionContext,
) -> usize {
    use xone_simulation::evm_fixture::SimulationErrorCode::*;
    let mut rejected = 0;
    let mut reject = |label: &str, code, phase: &str, change: &dyn Fn(&mut FixtureState)| {
        let mut changed = fixture.clone();
        change(&mut changed);
        let error =
            simulate_pancake_v3(bound, &changed, tx, &BUDGET, Default::default()).expect_err(label);
        assert_eq!(error.code, code, "{label}");
        assert_eq!(error.phase, phase, "{label}");
        if phase == "input_limit" {
            assert!(error.usage.reads > 0 && error.usage.gas_used > 0, "{label}");
        }
        rejected += 1;
    };
    let context = bound.context();
    reject(
        "router code",
        SimulationCodeMismatch,
        "runtime_code",
        &|f| account(f, pancake_v3::ROUTER).code = "0x00".into(),
    );
    reject("nonce", SimulationBindingMismatch, "funding", &|f| {
        account(f, &context.caller).nonce += 1
    });
    reject("native fees", SimulationBindingMismatch, "funding", &|f| {
        account(f, &context.caller).balance = Amount::zero()
    });
    reject(
        "genesis",
        SimulationBindingMismatch,
        "pancake_anchor",
        &|f| f.state_anchor.genesis_hash = format!("0x{:064x}", 1),
    );
    let lm = format!("0x{:064x}", 0x10008);
    let pool = &bound.pool().pool_id;
    reject(
        "unknown LM",
        SimulationObservationUnavailable,
        "lmPool()",
        &|f| account(f, pool).storage.retain(|s| s.slot != lm),
    );
    reject(
        "active LM",
        SimulationObservationMismatch,
        "lmPool()",
        &|f| {
            let slots = &mut account(f, pool).storage;
            slots.iter_mut().find(|s| s.slot == lm).unwrap().value = format!("0x{:064x}", 1);
        },
    );
    let mut one = [0; 32];
    one[31] = 1;
    let balance = mapping(&context.caller, [0; 32]);
    let allowance = mapping(pancake_v3::ROUTER, mapping(&context.caller, one));
    for (name, key) in [("balance", balance), ("allowance", allowance)] {
        reject(name, SimulationBindingMismatch, "input_limit", &|f| {
            let slots = &mut account(f, &context.sell_token).storage;
            let slot = format!("0x{}", hex::encode(key));
            let entry = slots.iter_mut().find(|s| s.slot == slot).unwrap();
            let limit = &bound.required_input().0;
            assert_eq!(entry.value, format!("0x{limit:064x}"));
            entry.value = format!("0x{:064x}", limit - 1u32);
        });
    }
    let budget = SimulationBudget {
        max_reads: 1,
        ..BUDGET
    };
    let error = simulate_pancake_v3(bound, fixture, tx, &budget, Default::default())
        .expect_err("read budget");
    assert_eq!(error.code, SimulationBudgetExceeded);
    rejected + 1
}

//! Evaluate ordinary amount estimates against a pinned archived Solana Bank.
//! This module has no HTTP or journal entry point.
use crate::{
    estimate::Estimate, exact_out::ExactOutRequest, preparation::SolanaAllocation, QuoteRequest,
    QuoteView,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use xone_config::ConfigSnapshot;
use xone_domain::{err, hash, Amount, BlockRef, Pool, Result, Snapshot, SnapshotRef};
use xone_state_replica::Replica;

#[derive(Deserialize)]
struct BankReport {
    scope: String,
    evidence_only: bool,
    chain: String,
    checksum: String,
    catalog_identity: String,
    bank_evidence_sha256: String,
    bank_evidence: Value,
}

#[derive(Deserialize)]
struct BankEvidence {
    archive_checksum: String,
    catalog_identity: String,
    genesis_hash: String,
    selected: ScopedBank,
}

#[derive(Deserialize)]
struct ScopedBank {
    block: BlockRef,
    scope_hash: String,
    adapter_set_hash: String,
    pools: Vec<Pool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteAuthority {
    payer: String,
    recipient: String,
}

/// All pins come from the verifier or its trusted inventory. The historical
/// data is installed only in a process-local replica dedicated to this replay.
pub fn replay(
    config: &ConfigSnapshot,
    report: Value,
    archive_checksum: &str,
    bank_evidence_sha256: &str,
    requests: Vec<Value>,
) -> Result<Value> {
    replay_with_authority(
        config,
        report,
        archive_checksum,
        bank_evidence_sha256,
        requests,
        None,
    )
}

pub fn validate_request_batch(requests: &[Value]) -> Result<()> {
    if !(1..=16).contains(&requests.len()) {
        return Err(err("HISTORICAL_QUOTE_REQUEST_LIMIT"));
    }
    if requests.iter().any(|request| !request.is_object()) {
        return Err(err("HISTORICAL_QUOTE_INVALID_REQUEST"));
    }
    Ok(())
}

pub fn replay_with_authority(
    config: &ConfigSnapshot,
    report: Value,
    archive_checksum: &str,
    bank_evidence_sha256: &str,
    requests: Vec<Value>,
    authority: Option<RouteAuthority>,
) -> Result<Value> {
    let bad = || err("HISTORICAL_QUOTE_BANK_BINDING");
    validate_request_batch(&requests)?;
    let report: BankReport = serde_json::from_value(report).map_err(|_| bad())?;
    if report.scope != "offline-native-wal-segment"
        || !report.evidence_only
        || !report.chain.starts_with("solana:")
        || !xone_domain::native_valuation::canonical_hex(archive_checksum, 32)
        || report.checksum != archive_checksum
        || report.bank_evidence_sha256 != bank_evidence_sha256
        || hash(&report.bank_evidence)? != bank_evidence_sha256
    {
        return Err(bad());
    }
    let evidence: BankEvidence = serde_json::from_value(report.bank_evidence).map_err(|_| bad())?;
    let chain = config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == report.chain)
        .ok_or_else(bad)?;
    if let Some(authority) = &authority {
        xone_domain::raydium::validate_pubkey(&authority.payer)?;
        xone_domain::raydium::validate_pubkey(&authority.recipient)?;
        if authority.payer == authority.recipient {
            return Err(err("HISTORICAL_QUOTE_AUTHORITY"));
        }
    }
    if evidence.archive_checksum != archive_checksum
        || evidence.catalog_identity != report.catalog_identity
        || evidence.genesis_hash != chain.genesis_hash
        || evidence.selected.block.chain_key != report.chain
    {
        return Err(bad());
    }
    let selected = evidence.selected;
    let adapters: BTreeSet<_> = selected
        .pools
        .iter()
        .map(|pool| &pool.adapter_version)
        .collect();
    if hash(&adapters)? != selected.adapter_set_hash {
        return Err(bad());
    }
    let request_hash = hash(&requests)?;
    let parsed = requests
        .iter()
        .map(|request| {
            let estimate = parse_request(request.clone(), &chain.key)?;
            let limits = estimate.limits(&config.config.routing)?;
            Ok((estimate, limits))
        })
        .collect::<Result<Vec<_>>>()?;
    let block = selected.block.clone();
    let policy = crate::quote_policy(config)?;
    let replica = Replica::with_quote_policy(
        vec![(chain.key.clone(), chain.owner_service.clone(), chain.assignment_version)],
        Default::default(),
        policy.clone(),
    );
    replica.install_baseline(Snapshot {
        reference: SnapshotRef {
            block: selected.block,
            schema_version: xone_domain::SCHEMA_VERSION,
            scope_hash: selected.scope_hash,
            adapter_set_hash: selected.adapter_set_hash,
            writer_epoch: 1,
            canonical_epoch: 1,
            online_generation: 1,
            journal_seq: 1,
            owner_service: chain.owner_service.clone(),
            owner_assignment_version: chain.assignment_version,
        },
        pools: selected.pools,
        source: "OFFLINE_ARCHIVED_BANK_EVIDENCE".into(),
        history_gaps: Vec::new(),
        history_gap_archive: None,
    })?;
    let view = replica.view(&chain.key)?;
    let search_policy_hash = &policy.search_policy_hash;
    let cancelled = AtomicBool::new(false);
    let mut estimates = Vec::with_capacity(requests.len());
    let mut route_replays = Vec::new();
    for (request, (estimate, limits)) in requests.into_iter().zip(parsed) {
        let context = authority
            .as_ref()
            .map(|authority| xone_execution_plan::Context {
                chain_key: chain.key.clone(),
                caller: authority.payer.clone(),
                recipient: authority.recipient.clone(),
                sell_token: request["sellToken"].as_str().unwrap_or_default().into(),
                buy_token: request["buyToken"].as_str().unwrap_or_default().into(),
                slippage_bps: 0,
                deadline_ms: block.timestamp_ms,
            });
        let deadline = Instant::now() + Duration::from_millis(config.config.api.quote_timeout_ms);
        let mut value = crate::estimate::calculate_with_limits(
            estimate,
            &view,
            &config.config.routing,
            limits,
            &cancelled,
            deadline,
            context.as_ref().map(|context| xone_routing::Funds {
                sender: &context.caller,
                recipient: &context.recipient,
            }),
            None,
        )?;
        value["requestSha256"] = json!(hash(&request)?);
        value["economicPolicyHash"] = json!(config.economic_hash);
        value["searchPolicyHash"] = json!(search_policy_hash);
        value["quality"]["quoteTimeoutMs"] = config.config.api.quote_timeout_ms.into();
        let result = value.as_object_mut().ok_or_else(bad)?;
        for key in [
            "snapshotRef",
            "quoteViewId",
            "graphVersion",
            "protocolViewIds",
            "quoteId",
        ] {
            result.remove(key);
        }
        if let Some(context) = context {
            value["quality"]["historicalSettlement"] = json!({
                "payer": context.caller,
                "recipient": context.recipient,
            });
            route_replays.push(route_replay(&view, context, &value)?);
        }
        if Instant::now() >= deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        estimates.push(value);
    }
    let mut report = json!({"scope":"OFFLINE_ARCHIVED_SOLANA_BANK_AMOUNT_ESTIMATES","evidence_only":true,
        "confers_readiness":false,"execution_supported":false,
        "archive_checksum":archive_checksum,"bank_evidence_sha256":bank_evidence_sha256,
        "catalog_identity":report.catalog_identity,"block":block,"scope_hash":view.reference.scope_hash,
        "request_sha256":request_hash,"routing_policy_hash":hash(&config.config.routing)?,
        "economic_policy_hash":config.economic_hash,
        "search_policy_hash":search_policy_hash,
        "search_policy_limits":crate::state_policy::search_policy_limits(config),
        "quote_timeout_ms":config.config.api.quote_timeout_ms,"estimate_request_binding_version":1,
        "estimates":estimates});
    if authority.is_some() {
        report["offline_route_replays"] = json!(route_replays);
    }
    Ok(report)
}

fn route_replay(
    view: &QuoteView,
    context: xone_execution_plan::Context,
    estimate: &Value,
) -> Result<Value> {
    let bad = || err("HISTORICAL_ROUTE_AMOUNT_BINDING");
    let amount = |field: &str| -> Result<Amount> {
        serde_json::from_value(estimate[field].clone()).map_err(|_| bad())
    };
    if estimate["quality"]["source"].as_str() != Some(view.source.as_str())
        || estimate["sellToken"].as_str() != Some(context.sell_token.as_str())
        || estimate["buyToken"].as_str() != Some(context.buy_token.as_str())
    {
        return Err(bad());
    }
    let output = amount("grossBuyAmount")?;
    let estimate_hash = hash(estimate)?;
    let routes = match estimate["kind"].as_str() {
        Some("EXACT_IN") => {
            let input = amount("consumedIn")?;
            if input != amount("sellAmount")? || amount("refund")? != Amount::zero() {
                return Err(bad());
            }
            let routes: Vec<_> =
                serde_json::from_value(estimate["routes"].clone()).map_err(|_| bad())?;
            SolanaAllocation::ExactIn(&routes).into_route(
                view,
                context,
                estimate_hash.clone(),
                &output,
                &input,
                &output,
            )?
        }
        Some("EXACT_OUT") => {
            let input = amount("requiredSellAmount")?;
            let budget = amount("inputBudget")?;
            if output != amount("minBuyAmount")?
                || output != amount("buyAmount")?
                || budget != amount("maxSellAmount")?
                || input > budget
                || &input.0 + &amount("unusedInputBudget")?.0 != budget.0
                || amount("refund")? != Amount::zero()
            {
                return Err(bad());
            }
            let routes: Vec<_> =
                serde_json::from_value(estimate["routes"].clone()).map_err(|_| bad())?;
            SolanaAllocation::ExactOut(&routes).into_route(
                view,
                context,
                estimate_hash.clone(),
                &input,
                &input,
                &output,
            )?
        }
        _ => return Err(bad()),
    };
    Ok(
        json!({"estimate_sha256": estimate_hash, "recipe": xone_execution_preparation::archived_swap_plan(&routes)?}),
    )
}

fn parse_request(request: Value, chain: &str) -> Result<Estimate> {
    let bad = || err("HISTORICAL_QUOTE_REQUEST");
    if request["chainKey"] != chain
        || request["verification"] != "FAST"
        || [&request["caller"], &request["recipient"]]
            .iter()
            .any(|field| !field.is_null() && field.as_str() != Some(""))
        || !request["statePolicy"].is_null()
    {
        return Err(bad());
    }
    for token in ["sellToken", "buyToken"] {
        xone_execution_plan::exact_out::validate_chain_address(
            chain,
            request[token].as_str().ok_or_else(bad)?,
        )?;
    }
    match request["kind"].as_str() {
        Some("EXACT_IN") => {
            let request: QuoteRequest = serde_json::from_value(request).map_err(|_| bad())?;
            request.validate()?;
            Ok(request.into())
        }
        Some("EXACT_OUT") => {
            let request: ExactOutRequest = serde_json::from_value(request).map_err(|_| bad())?;
            request.validate()?;
            Ok(request.into())
        }
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_bank_reuses_both_estimators_and_binds_offline_evidence() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../test/contracts/raydium-execution-bank.json"
        ))
        .unwrap();
        let case = &fixture["cases"][0];
        let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let cpmm = pool.raydium_cpmm.as_ref().unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let chain = config
            .config
            .chains
            .iter_mut()
            .find(|chain| chain.key == "solana:localnet")
            .unwrap();
        chain.key = pool.chain_key.clone();
        chain.genesis_hash = case["genesis"].as_str().unwrap().into();
        let block = BlockRef {
            chain_key: chain.key.clone(),
            number_or_slot: cpmm.bank_slot,
            hash: case["blockhash"].as_str().unwrap().into(),
            parent_hash: "11111111111111111111111111111111".into(),
            timestamp_ms: cpmm.bank_unix_timestamp * 1000,
        };
        let archive = "a".repeat(64);
        let catalog = "b".repeat(64);
        let evidence = json!({
            "archive_checksum":archive,"catalog_identity":catalog,"genesis_hash":chain.genesis_hash,
            "selected":{"block":block,"scope_hash":xone_domain::scope_hash(std::slice::from_ref(&pool)).unwrap(),
                "adapter_set_hash":hash(&[&pool.adapter_version]).unwrap(),"pools":[pool]}
        });
        let pin = hash(&evidence).unwrap();
        let report = json!({"scope":"offline-native-wal-segment", "evidence_only":true,
            "chain":chain.key,"checksum":archive,"catalog_identity":catalog,
            "bank_evidence_sha256":pin,"bank_evidence":evidence});
        let sell = &case["requiredInput"];
        let buy = &case["target"];
        let common = json!({"chainKey":chain.key,"sellToken":pool.token0,"buyToken":pool.token1,
            "verification":"FAST","slippageBps":50});
        let mut exact_in = common.clone();
        exact_in["kind"] = json!("EXACT_IN");
        exact_in["sellAmount"] = sell.clone();
        let mut exact_out = common;
        exact_out["kind"] = json!("EXACT_OUT");
        exact_out["buyAmount"] = buy.clone();
        exact_out["maxSellAmount"] = sell.clone();

        let result = replay(
            &config,
            report.clone(),
            &archive,
            &pin,
            vec![exact_in.clone(), exact_out],
        )
        .unwrap();
        assert_eq!(result["block"], json!(block));
        assert_eq!(result["confers_readiness"], false);
        assert_eq!(result["estimates"][0]["grossBuyAmount"], *buy);
        assert_eq!(result["estimates"][1]["requiredSellAmount"], *sell);
        for estimate in result["estimates"].as_array().unwrap() {
            assert_eq!(estimate["estimateOnly"], true);
            assert_eq!(estimate["verification"]["level"], "INDICATIVE");
            for key in [
                "snapshotRef",
                "quoteViewId",
                "graphVersion",
                "protocolViewIds",
                "quoteId",
            ] {
                assert!(estimate.get(key).is_none());
            }
        }

        let mut altered = report.clone();
        altered["bank_evidence"]["selected"]["block"]["timestamp_ms"] = json!(1);
        assert_eq!(
            replay(&config, altered, &archive, &pin, vec![exact_in.clone()])
                .unwrap_err()
                .0,
            "HISTORICAL_QUOTE_BANK_BINDING"
        );
        exact_in["caller"] = case["caller"].clone();
        assert_eq!(
            replay(&config, report, &archive, &pin, vec![exact_in])
                .unwrap_err()
                .0,
            "HISTORICAL_QUOTE_REQUEST"
        );
    }
}

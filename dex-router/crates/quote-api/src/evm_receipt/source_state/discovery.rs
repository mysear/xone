//! Access lists are hints only. Storage values come exclusively from the
//! subsequent proof pass, and the transaction is never given an access list.
use super::{
    json, mismatch, pancake_v3, primary_rpc_with_budget, quantity_u64, receipt_bytes, Api,
    FixtureState, Result, StorageEntry,
};
use crate::local_simulation::MAX_FIXTURE_SLOTS;
use std::collections::{BTreeMap, BTreeSet};
use xone_simulation::evm_fixture::pancake_v3_layout;

pub(super) const CALLS: usize = 8;

fn balance(owner: &str) -> String {
    format!("0x70a08231{:0>64}", &owner[2..])
}

pub(super) async fn extend(
    api: &Api,
    state: &mut FixtureState,
    bound: &pancake_v3::BoundSwap<'_>,
    gas: u64,
    height: &str,
    left: &mut usize,
) -> Result<usize> {
    let c = bound.context();
    let pool = bound.pool().pool_id.as_str();
    let router = pancake_v3::ROUTER;
    let sell = c.sell_token.as_str();
    let buy = c.buy_token.as_str();
    let mut keys = BTreeMap::new();
    let initial: usize = state.accounts.iter().map(|a| a.storage.len()).sum();
    for address in [pool, router, bound.executor().factory.as_str(), sell, buy] {
        let account = state
            .accounts
            .iter()
            .find(|a| a.address == address && a.code != "0x")
            .ok_or_else(mismatch)?;
        let mut slots = BTreeSet::new();
        for entry in &account.storage {
            slots.insert(receipt_bytes::<32>(&json!(entry.slot))?);
        }
        keys.insert(address, slots);
    }
    let mut total = initial;
    let mut add = |address: &str, slot: [u8; 32]| {
        let Some(slots) = keys.get_mut(address) else {
            return false;
        };
        if slots.insert(slot) {
            total += 1;
        }
        total <= MAX_FIXTURE_SLOTS
    };
    pancake_v3_layout(bound, &mut add).map_err(|_| mismatch())?;

    // Settlement reads include router balances even if a token takes the
    // direct pool-to-recipient path. Probe them with the same caller as REVM.
    let requests: [(&str, String); CALLS] = [
        (router, bound.transaction().data.clone()),
        (sell, balance(&c.caller)),
        (buy, balance(&c.recipient)),
        (sell, balance(pool)),
        (buy, balance(pool)),
        (sell, balance(router)),
        (buy, balance(router)),
        (
            sell,
            format!("0xdd62ed3e{:0>64}{:0>64}", &c.caller[2..], &router[2..]),
        ),
    ];
    for (target, data) in requests {
        let result = primary_rpc_with_budget(
            api,
            pancake_v3::CHAIN,
            "eth_createAccessList",
            json!([{"from": c.caller, "to":target, "data":data,
                "gas":format!("0x{gas:x}"), "value":"0x0"},height]),
            Some(left),
        )
        .await?;
        if result.get("error").is_some()
            || quantity_u64(&result["gasUsed"]).map_err(|_| mismatch())? > gas
        {
            return Err(mismatch());
        }
        for entry in result["accessList"].as_array().ok_or_else(mismatch)? {
            let address = entry["address"].as_str().ok_or_else(mismatch)?;
            let slots = entry["storageKeys"].as_array().ok_or_else(mismatch)?;
            if slots.is_empty() && !state.accounts.iter().any(|a| a.address == address) {
                return Err(mismatch());
            }
            for key in slots {
                if !add(address, receipt_bytes::<32>(key).map_err(|_| mismatch())?) {
                    return Err(mismatch());
                }
            }
        }
    }
    for account in &mut state.accounts {
        if let Some(slots) = keys.remove(account.address.as_str()) {
            // Values are overwritten by apply_proof before the worker can run.
            account.storage = slots
                .into_iter()
                .map(|slot| StorageEntry {
                    slot: format!("0x{}", hex::encode(slot)),
                    value: String::new(),
                })
                .collect();
        }
    }
    Ok(total - initial)
}

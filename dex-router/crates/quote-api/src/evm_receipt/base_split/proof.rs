//! Verify the native post-state of a block-ending split against its Jovian header.
use super::super::{keccak256, source_state::verify_account};
use super::{err, json, receipt_bytes, rpc, Api, Result, Value, BASE, MISMATCH};
use alloy_primitives::B256;
use futures_util::future::try_join_all;
use std::collections::BTreeSet;

pub(super) async fn check(
    api: &Api,
    block: &Value,
    receipt: &Value,
    code: &[u8],
    balances: &Value,
) -> Result<Value> {
    let bad = || err(MISMATCH);
    let root = B256::from(receipt_bytes::<32>(&block["stateRoot"])?);
    let payer = receipt["from"].as_str().ok_or_else(bad)?;
    let executor = receipt["to"].as_str().ok_or_else(bad)?;
    let native = balances["nativeAccounts"].as_object().ok_or_else(bad)?;
    if !native.contains_key(payer) {
        return Err(bad());
    }
    // Fee roles can overlap each other, the payer or the executor. Check
    // each account once, applying all matching constraints to that leaf.
    let mut owners: BTreeSet<_> = native.keys().map(String::as_str).collect();
    owners.insert(executor);
    let code_hash = B256::from(keccak256(code));
    let proofs = try_join_all(owners.into_iter().map(|owner| async move {
        let response = rpc(
            api,
            BASE,
            "eth_getProof",
            json!([owner, [], {"blockHash":block["hash"], "requireCanonical":true}]),
        )
        .await?;
        if response["storageProof"].as_array().map(Vec::len) != Some(0) {
            return Err(bad());
        }
        let account = verify_account(root, owner, Some(true), &response)
            .map_err(|_| bad())?
            .ok_or_else(bad)?;
        Ok((owner, account))
    }))
    .await?;
    let mut accounts = serde_json::Map::new();
    for (owner, account) in proofs {
        if (owner == executor && account.code_hash != code_hash)
            || (owner == payer && balances["nonceAfter"] != account.nonce)
        {
            return Err(bad());
        }
        if let Some(amounts) = native.get(owner) {
            let amount = account.balance.to_string();
            if amounts["after"] != amount {
                return Err(bad());
            }
            accounts.insert(owner.to_owned(), Value::String(amount));
        }
    }
    Ok(json!({
        "blockHash":block["hash"], "stateRoot":block["stateRoot"],
        "payer":payer, "executor":executor, "executorCodeHash":format!("{code_hash:#x}"),
        "nonceAfter":balances["nonceAfter"], "nativeAccounts":accounts
    }))
}

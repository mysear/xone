//! Project the signed split's post-state into the archived Base token layouts.
use super::super::{
    rpc,
    source_state::{verify_account, verify_word},
};
use super::{
    bad, bound_swap, json, keccak256, receipt_bytes, Amount, Api, Result, Settlement, Swap, Value,
    USDC, WETH,
};
use alloy_primitives::{b256, B256};
use std::collections::BTreeMap;

// Base block 63180533, prestate-evidence-v2.json. Require the proxy, its
// implementation pointer and the implementation runtime at the same root.
const WETH_CODE: B256 = b256!("8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c");
const USDC_CODE: B256 = b256!("a6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab");
const POINTER: B256 = b256!("7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3");
const IMPLEMENTATION: &str = "0x2ce6311ddae708829bc0784c967b7d77d19fd779";
const IMPLEMENTATION_CODE: B256 =
    b256!("11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873");

fn padded(address: &str) -> Result<[u8; 32]> {
    let mut word = [0; 32];
    word[12..].copy_from_slice(&receipt_bytes::<20>(&json!(address))?);
    Ok(word)
}

fn mapping(address: &str, slot: [u8; 32]) -> Result<[u8; 32]> {
    let mut data = [0; 64];
    data[..32].copy_from_slice(&padded(address)?);
    data[32..].copy_from_slice(&slot);
    Ok(keccak256(&data))
}

fn amount(value: &Value) -> Result<[u8; 32]> {
    value
        .as_str()
        .ok_or_else(bad)?
        .parse::<Amount>()?
        .to_be_bytes()
}

struct Account {
    address: &'static str,
    code: B256,
    // Slot -> (expected word, packed USDC balance).
    slots: BTreeMap<[u8; 32], ([u8; 32], bool)>,
}

impl Account {
    fn add(&mut self, key: [u8; 32], expected: [u8; 32], packed: bool) -> Result<()> {
        if self.slots.insert(key, (expected, packed)).is_some() {
            return Err(bad());
        }
        Ok(())
    }

    fn verify(&self, root: B256, response: &Value) -> Result<()> {
        let account = verify_account(root, self.address, Some(true), response)?.ok_or_else(bad)?;
        let entries = response["storageProof"].as_array().ok_or_else(bad)?;
        if account.code_hash != self.code || entries.len() != self.slots.len() {
            return Err(bad());
        }
        for (slot, (expected, packed)) in &self.slots {
            let key = format!("0x{}", hex::encode(slot));
            let entry = entries
                .iter()
                .find(|entry| entry["key"] == key)
                .ok_or_else(bad)?;
            let mut word = verify_word(account.storage_root, *slot, entry)?;
            if *packed {
                // FiatTokenV2_2 stores the blacklist flag in bit 255.
                word[0] &= 0x7f;
            }
            if &word != expected {
                return Err(bad());
            }
        }
        Ok(())
    }
}

fn projection(
    swap: &Swap,
    settlement: &Value,
    hash: &Value,
    root: &Value,
) -> Result<(Value, Vec<Account>)> {
    let balances = &settlement["balances"];
    let audit = &balances["poolAudit"];
    let pools = audit["pools"].as_object().ok_or_else(bad)?;
    if pools.len() != swap.pools.len()
        || settlement["recipient"] != swap.recipient
        || settlement["sellToken"] != swap.sell
        || settlement["buyToken"] != swap.buy
    {
        return Err(bad());
    }
    let allowance = &audit["allowance"]["after"];
    let mut accounts = Vec::new();
    let mut tokens = json!({});
    for (token, side, owner, after) in [
        (
            swap.sell,
            "sell",
            &swap.caller,
            &balances["callerSellAfter"],
        ),
        (
            swap.buy,
            "buy",
            &swap.recipient,
            &balances["recipientBuyAfter"],
        ),
    ] {
        let (code, index) = match token {
            WETH => (WETH_CODE, 3),
            USDC => (USDC_CODE, 9),
            _ => return Err(bad()),
        };
        let mut plan = Account {
            address: token,
            code,
            slots: BTreeMap::new(),
        };
        let mut summary = json!({"codeHash":format!("{code:#x}"),"balances":{}});
        let mut slot = [0; 32];
        slot[31] = index;
        for (who, balance) in [
            (owner.as_str(), after),
            (swap.executor.as_str(), &audit["executor"][side]["after"]),
        ]
        .into_iter()
        .chain(
            swap.pools
                .iter()
                .map(|&pool| (pool, &audit["pools"][pool][side]["after"])),
        ) {
            plan.add(mapping(who, slot)?, amount(balance)?, token == USDC)?;
            summary["balances"][who] = balance.clone();
        }
        if token == swap.sell {
            slot[31] += 1;
            let key = mapping(&swap.executor, mapping(&swap.caller, slot)?)?;
            plan.add(key, amount(allowance)?, false)?;
        }
        if token == USDC {
            plan.add(POINTER.0, padded(IMPLEMENTATION)?, false)?;
            accounts.push(Account {
                address: IMPLEMENTATION,
                code: IMPLEMENTATION_CODE,
                slots: BTreeMap::new(),
            });
            summary["implementation"] =
                json!({"address":IMPLEMENTATION,"codeHash":format!("{IMPLEMENTATION_CODE:#x}")});
        }
        accounts.push(plan);
        tokens[token] = summary;
    }
    Ok((
        json!({"blockHash":hash,"stateRoot":root,"tokens":tokens,
        "allowance":{"token":swap.sell,"owner":swap.caller,"spender":swap.executor,"after":allowance}}),
        accounts,
    ))
}

pub(crate) fn validate_token_proof(binding: &Value, obs: &Value, proof: &Value) -> Result<()> {
    let swap = bound_swap(binding)?;
    let (expected, _) = projection(
        &swap,
        &obs["settlement"],
        &obs["blockHash"],
        &obs["stateProof"]["stateRoot"],
    )?;
    if proof != &expected {
        return Err(bad());
    }
    Ok(())
}

impl Settlement {
    pub(in crate::evm_receipt) async fn token_proof(
        &self,
        api: &Api,
        block: &Value,
    ) -> Result<Value> {
        let root = B256::from(receipt_bytes::<32>(&block["stateRoot"])?);
        let (summary, accounts) =
            projection(&self.swap, &self.value, &block["hash"], &block["stateRoot"])?;
        futures_util::future::try_join_all(accounts.into_iter().map(|account| async move {
            let slots: Vec<_> = account
                .slots
                .keys()
                .map(|key| format!("0x{}", hex::encode(key)))
                .collect();
            let response = rpc(
                api,
                "evm:8453",
                "eth_getProof",
                json!([account.address,slots,
                {"blockHash":block["hash"],"requireCanonical":true}]),
            )
            .await?;
            account.verify(root, &response).map_err(|_| bad())
        }))
        .await?;
        Ok(summary)
    }
}

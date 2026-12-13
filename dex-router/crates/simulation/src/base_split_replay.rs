//! Independent local Shanghai replay of the Base WETH/USDC two-pool archive.
//! The caller supplies the validated archive_job and a strict image. The ledger
//! is synthetic, and this path cannot attest the OP fork, fees or inclusion.
use crate::revm_backend::{
    execute, ExecutionControl, ExecutionLimits, ImageData, StateImage, TransactionRequest,
};
use revm::primitives::{keccak256, Address, BlockEnv, SpecId, TxEnv, TxKind, U256};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};
use xone_domain::{err, hash, Amount, BlockRef, Error, Result};

const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const EXECUTOR: &str = "0x0000000000000000000000000000000000002090";
// Pinned local solc 0.8.26 runtimes and the original contracts executed at
// Base 63180533, including the Slipstream implementation and its dependencies.
const EXECUTOR_SHA: &str = "9aecd976f98f98ee19cd9bc99fc2bf56e93123fa1981e226eb4696a8d29520a4";
const LEDGER_SHA: &str = "697abcfc97dec412e338828eff803598b354d6f834ae8d6863e073d2667fdeee";
const RUNTIMES: [(&str, &str); 9] = [
    (EXECUTOR, EXECUTOR_SHA),
    (WETH, LEDGER_SHA),
    (USDC, LEDGER_SHA),
    (
        SLIP,
        "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2",
    ),
    (
        UNI,
        "0d14cff6e9be9c1cf4ff7a4856a44e5d17b8a92db7e1f41f2fb5e73ad8b5419a",
    ),
    (
        "0xec8e5342b19977b4ef8892e02d8daecfa1315831",
        "32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a",
    ),
    (
        "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a",
        "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6",
    ),
    (
        "0x090b2a6bb475c00e2256e2095a60887cd710803b",
        "a8635209cdb0e4b9732691556d0d3f9b1cb210881272e8495f58a7ebce61661c",
    ),
    (
        "0x16613524e02ad97edfef371bc883f2f5d6c480a5",
        "621bb8e29a36ec7d8319e019a2ec47de06fee83e332465a893bd0b34955dff74",
    ),
];

fn invalid() -> Error {
    err("BASE_REPLAY_BINDING")
}

fn address(s: &str) -> Result<Address> {
    let value: Address = s.parse().map_err(|_| invalid())?;
    if value.is_zero() || format!("{value:#x}") != s {
        return Err(invalid());
    }
    Ok(value)
}

fn amount(n: &Amount) -> Result<U256> {
    Ok(U256::from_be_bytes(n.to_be_bytes()?))
}

#[derive(Deserialize)]
struct Leg {
    pool: String,
    sold: Amount,
    bought: Amount,
}

#[derive(Deserialize)]
struct Call {
    exact: bool,
    zero: bool,
    legs: [Leg; 2],
    budget: Amount,
    deadline: u64,
}

fn address_word(owner: Address) -> [u8; 32] {
    let mut bytes = [0; 32];
    bytes[12..].copy_from_slice(owner.as_slice());
    bytes
}

fn slot(owner: Address, index: U256) -> U256 {
    let mut key = [0; 64];
    key[..32].copy_from_slice(&address_word(owner));
    key[32..].copy_from_slice(&index.to_be_bytes::<32>());
    U256::from_be_slice(keccak256(key).as_slice())
}

// Reconstruct the nine static ABI words independently of the quote encoder.
fn calldata(
    c: &Call,
    sender: Address,
    receiver: Address,
    spent: U256,
    received: U256,
) -> Result<Vec<u8>> {
    let selector =
        keccak256(b"execute(bool,bool,bool,address,address,uint256,uint256,uint256,uint256)");
    let mut bytes = selector[..4].to_vec();
    for value in [c.exact, c.zero, c.legs[0].pool == SLIP] {
        bytes.extend(U256::from(u8::from(value)).to_be_bytes::<32>());
    }
    bytes.extend(address_word(sender));
    bytes.extend(address_word(receiver));
    for leg in &c.legs {
        bytes.extend(if c.exact { &leg.bought } else { &leg.sold }.to_be_bytes()?);
    }
    bytes.extend(if c.exact { spent } else { received }.to_be_bytes::<32>());
    bytes.extend(U256::from(c.deadline).to_be_bytes::<32>());
    Ok(bytes)
}

// Ordered, fixed-width entries. Account code hashes are checked against the
// bytecode table by StateImage::new before executing any code.
fn image_digest(image: &ImageData) -> String {
    let mut digest = Sha256::new();
    digest.update(b"base-split-local-image/1");
    for (addr, account) in &image.accounts {
        digest.update([0]);
        digest.update(addr.as_slice());
        digest.update([u8::from(account.is_some())]);
        if let Some(info) = account {
            digest.update(info.nonce.to_be_bytes());
            digest.update(info.balance.to_be_bytes::<32>());
            digest.update(info.code_hash.as_slice());
        }
    }
    for ((addr, key), value) in &image.storage {
        digest.update([1]);
        digest.update(addr.as_slice());
        digest.update(key.to_be_bytes::<32>());
        digest.update(value.to_be_bytes::<32>());
    }
    for (height, block) in &image.block_hashes {
        digest.update([2]);
        digest.update(height.to_be_bytes());
        digest.update(block.as_slice());
    }
    for code in image.bytecodes.keys() {
        digest.update([3]);
        digest.update(code.as_slice());
    }
    hex::encode(digest.finalize())
}

/// Run one independently supplied archive call. The local model funds the
/// caller with its entire budget and grants only the exact required allowance.
pub fn replay(
    image: ImageData,
    block: &Value,
    call: &Value,
    origin: &str,
    recipient: &str,
    ledger_sha256: &str,
    limits: ExecutionLimits,
    control: ExecutionControl,
) -> Result<Value> {
    let block: BlockRef = serde_json::from_value(block.clone()).map_err(|_| invalid())?;
    let c: Call = serde_json::from_value(call.clone()).map_err(|_| invalid())?;
    if block.chain_key != "evm:8453"
        || block.number_or_slot != 63_180_533
        || block.timestamp_ms != 1_795_826_482_000
        || block.hash != "0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484"
        || block.parent_hash != "0x18389e5fadbc238abedc7453c37342d8c402eda18f0b3152bc6133e6df95c18a"
        || c.deadline < block.timestamp_ms / 1000
        || !matches!(
            (c.legs[0].pool.as_str(), c.legs[1].pool.as_str()),
            (SLIP, UNI) | (UNI, SLIP)
        )
        || ledger_sha256 != LEDGER_SHA
    {
        return Err(invalid());
    }
    let sender = address(origin)?;
    let receiver = address(recipient)?;
    let target = address(EXECUTOR)?;
    let (sell, buy) = if c.zero { (WETH, USDC) } else { (USDC, WETH) };
    let budget = amount(&c.budget)?;
    let spent = amount(&c.legs[0].sold)?
        .checked_add(amount(&c.legs[1].sold)?)
        .ok_or_else(invalid)?;
    let received = amount(&c.legs[0].bought)?
        .checked_add(amount(&c.legs[1].bought)?)
        .ok_or_else(invalid)?;
    let unspent = budget.checked_sub(spent).ok_or_else(invalid)?;
    let input = calldata(&c, sender, receiver, spent, received)?;
    let bound = &call["bound"];
    let mut payload = bound.clone();
    let digest = payload
        .as_object_mut()
        .ok_or_else(invalid)?
        .insert("binding_hash".to_owned(), json!(""))
        .ok_or_else(invalid)?;
    if digest != hash(&("base-v3-split/1", &payload))?
        || (!c.exact && !unspent.is_zero())
        || bound["exact_out"] != c.exact
        || bound["min_output"] != received.to_string()
        || bound["max_input"] != spent.to_string()
        || bound["pool_state_hashes"]
            != json!({
                (SLIP):"9ae95678f0d3141db5f010a06bc87457e9c1f741c150c8dd08cc67008c23c271",
                (UNI):"b970b99a850a4115f58dfd26a4e205aa4a0ccbf81f6fecc355e13b116fc26494"
            })
        || bound["executor"] != json!({"target":EXECUTOR,"code_sha256":EXECUTOR_SHA})
        || bound["transaction"]
            != json!({"chain_key":"evm:8453","from":origin,"to":EXECUTOR,"value":"0","data":format!("0x{}",hex::encode(&input))})
        || bound["allowance"]
            != json!({"token":sell,"owner":origin,"spender":EXECUTOR,"amount":spent.to_string()})
    {
        return Err(invalid());
    }
    let (sell, buy) = (address(sell)?, address(buy)?);
    let image = Arc::new(StateImage::new(image).map_err(|_| err("BASE_REPLAY_IMAGE"))?);
    let pre = image.data();
    for (addr, expected) in RUNTIMES {
        let code = pre
            .accounts
            .get(&address(addr)?)
            .and_then(Option::as_ref)
            .and_then(|account| pre.bytecodes.get(&account.code_hash))
            .ok_or_else(|| err("BASE_REPLAY_RUNTIME"))?;
        if hex::encode(Sha256::digest(code.as_ref())) != expected {
            return Err(err("BASE_REPLAY_RUNTIME"));
        }
    }
    for index in 0..4u64 {
        if pre.storage.get(&(target, U256::from(index))) != Some(&U256::ZERO) {
            return Err(err("BASE_REPLAY_EXECUTOR_STATE"));
        }
    }
    let request = TransactionRequest {
        fork: SpecId::SHANGHAI,
        chain_id: 8453,
        block: BlockEnv {
            number: U256::from(block.number_or_slot),
            timestamp: U256::from(block.timestamp_ms / 1000),
            coinbase: Address::ZERO,
            gas_limit: U256::from(30_000_000u64),
            basefee: U256::ZERO,
            blob_excess_gas_and_price: None,
            ..Default::default()
        },
        tx: TxEnv {
            caller: sender,
            transact_to: TxKind::Call(target),
            data: input.into(),
            nonce: Some(0),
            chain_id: Some(8453),
            gas_limit: 12_000_000,
            gas_price: U256::ZERO,
            ..Default::default()
        },
    };
    let output = execute(image.clone(), request, limits, control).map_err(|e| err(e.reason()))?;
    let result = output.result_and_state.result;
    let mut expected = spent.to_be_bytes::<32>().to_vec();
    expected.extend(received.to_be_bytes::<32>());
    if !result.is_success() || result.output().map(|v| v.as_ref()) != Some(expected.as_slice()) {
        return Err(err("BASE_REPLAY_SETTLEMENT"));
    }
    let mut ledger = BTreeMap::new();
    let balance = |owner| slot(owner, U256::ZERO);
    let allowance = slot(target, slot(sender, U256::from(1)));
    ledger.insert((sell, balance(sender)), (budget, unspent));
    ledger.insert((sell, allowance), (spent, U256::ZERO));
    ledger.insert((buy, balance(receiver)), (U256::ZERO, received));
    let reserve = U256::from(1) << 160usize;
    for leg in &c.legs {
        let key = balance(address(&leg.pool)?);
        let paid = reserve
            .checked_add(amount(&leg.sold)?)
            .ok_or_else(invalid)?;
        let sent = reserve
            .checked_sub(amount(&leg.bought)?)
            .ok_or_else(invalid)?;
        ledger.insert((sell, key), (reserve, paid));
        ledger.insert((buy, key), (reserve, sent));
    }
    let mut changes = BTreeMap::new();
    for (account, state) in &output.result_and_state.state {
        if state.is_created() || state.is_selfdestructed() {
            return Err(err("BASE_REPLAY_ACCOUNT"));
        }
        for (key, value) in state.changed_storage_slots() {
            let change = (value.original_value(), value.present_value());
            if *account == target
                || ((*account == sell || *account == buy)
                    && ledger.remove(&(*account, *key)) != Some(change))
            {
                return Err(err("BASE_REPLAY_UNEXPECTED_WRITE"));
            }
            changes.insert(
                format!("{account:#x}:{key:#066x}"),
                [change.0.to_string(), change.1.to_string()],
            );
        }
    }
    if !ledger.is_empty() {
        return Err(err("BASE_REPLAY_MISSING_PAYMENT"));
    }
    let telemetry = output.telemetry;
    Ok(json!({
        "binding_hash":digest, "block":block, "scope":"BASE_LOCAL_SHANGHAI_LEDGER",
        "image_sha256":image_digest(pre),"state_delta_sha256":hash(&changes)?,
        "storage_reads":telemetry.reads.storage,"instructions":telemetry.instructions,
        "spent":spent.to_string(),"received":received.to_string(),"unspent":unspent.to_string(),
        "allowance_before":spent.to_string(),"allowance_after":"0","legs":call["legs"],
        "call_result":format!("0x{}",hex::encode(expected)), "gas_used":result.gas_used(),
        "verified":false,"production":false,"submitted":false
    }))
}

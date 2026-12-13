//! Exact-output BTC.b/USDT swaps through USDC on Avalanche. Only the
//! specified input is authorized. Any intermediate surplus goes to the payer.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    lfj_single::{Allowance, Executor},
    word, Transaction,
};
use serde::Serialize;
use std::collections::BTreeMap;
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, lfj, Amount, Pool, Result};
use xone_routing::{exact_out as reverse, Edge, Funds};

const LFJ: &str = "0x2d8c887a9b691f2b185d76cb3f7408163bc6717d";
const V3: &str = "0x804226ca4edb38e7ef56d16d16e92dc3223347a0";
const BTC: &str = "0x152b9d0fdc40c096757f570a51e494bd4b943e50";
const USDT: &str = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const UNSUPPORTED: &str = "EXECUTION_ADAPTER_UNSUPPORTED";
const MISMATCH: &str = "EXECUTION_QUOTE_MISMATCH";

#[derive(Debug, Serialize)]
pub struct BoundSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub allowance: Allowance,
    pub pool_state_hashes: BTreeMap<String, String>,
    pub max_input: Amount,
    pub mid_input: Amount,
    pub mid_delivered: Amount,
    pub intermediate_surplus: Amount,
    pub min_output: Amount,
    pub expected_output: Amount,
    pub output_surplus: Amount,
    pub lfj_first: bool,
    pub plan_hash: String,
    pub binding_hash: String,
}

pub fn matches_route(edges: &[Edge]) -> bool {
    let [first, second] = edges else { return false };
    let is_lfj = |e: &Edge| e.pool_id == LFJ && e.protocol == lfj::PROFILE;
    let is_v3 = |e: &Edge| e.pool_id == V3 && e.protocol == "uniswap-v3";
    (is_lfj(first) && is_v3(second)) || (is_v3(first) && is_lfj(second))
}

fn deployment(pools: &[Pool]) -> Result<BTreeMap<String, Pool>> {
    let get = |id: &str| {
        pools
            .iter()
            .find(|p| p.pool_id == id)
            .ok_or_else(|| err(UNSUPPORTED))
    };
    let pair = get(LFJ)?;
    let uni = get(V3)?;
    let lb = pair.lfj.as_ref().ok_or_else(|| err(UNSUPPORTED))?;
    let core = uni.v3.as_ref().ok_or_else(|| err(UNSUPPORTED))?;
    if pair.token0 != BTC
        || pair.token1 != USDC
        || pair.token_behavior != "standard"
        || lb.bin_step != 25
        || lb.implementation != "0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f"
        || lb.token0_code_sha256
            != "04c21a87869e6bb763c7295c707de253b07065ff13d659aeff5df235b3c1147b"
        || lb.token1_code_sha256
            != "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b"
        || uni.token0 != USDT
        || uni.token1 != USDC
        || uni.fee_numerator != 100
        || uni.fee_denominator != 1_000_000
        || core.tick_spacing != 1
        || core.code_sha256 != "5036bedd575ba1a1dcf52feb7bf803ccce33d7899d0686ede8b496278ac38795"
    {
        return Err(err(UNSUPPORTED));
    }
    Ok(BTreeMap::from([
        (LFJ.into(), pair.clone()),
        (V3.into(), uni.clone()),
    ]))
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    let ctx = &plan.context;
    validate_evm_scope(&plan.snapshot, pools, ctx)?;
    if now_ms < plan.snapshot.block.timestamp_ms || now_ms >= ctx.deadline_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    for account in [&ctx.caller, &ctx.recipient, &executor.target] {
        nonzero_address(account)?;
    }
    code_hash(&executor.code_sha256)?;
    let [leg] = plan.allocation.routes.as_slice() else {
        return Err(err(UNSUPPORTED));
    };
    if ctx.chain_key != "evm:43114"
        || !matches_route(&leg.edges)
        || executor.target == ctx.caller
        || executor.target == ctx.recipient
        || leg
            .edges
            .iter()
            .any(|e| e.orca_two_hop || e.from_token.is_some())
    {
        return Err(err(UNSUPPORTED));
    }
    let lfj_first = leg.edges[0].pool_id == LFJ;
    let (sell, buy) = if lfj_first { (BTC, USDT) } else { (USDT, BTC) };
    if ctx.sell_token != sell
        || ctx.buy_token != buy
        || !leg.edges[0].zero_for_one
        || leg.edges[1].zero_for_one
        || leg.edges[0].to != USDC
        || leg.edges[1].to != buy
    {
        return Err(err(UNSUPPORTED));
    }

    let state = deployment(pools)?;
    let funds = Funds {
        sender: &ctx.caller,
        recipient: &ctx.recipient,
    };
    // The replay checks the payer and recipient. Check the contract, too,
    // because it receives the first hop and pays for the second.
    reverse::validate_avalanche_lfj_combination(
        &state,
        leg.edges.iter(),
        Funds {
            recipient: &executor.target,
            ..funds
        },
    )?;
    let pool_state_hashes = state
        .iter()
        .map(|(id, p)| Ok((id.clone(), hash(p)?)))
        .collect::<Result<_>>()?;
    let (expected, _) =
        reverse::evaluate_path_owned(state, &leg.edges, &plan.min_buy_amount, Some(funds))?;
    if hash(&expected)? != hash(leg)?
        || expected.amount_in != plan.allocation.required_input
        || expected.amount_in > plan.max_sell_amount
        || &expected.amount_out != plan.allocation.gross_output()
        || expected.amount_out < plan.min_buy_amount
    {
        return Err(err(MISMATCH));
    }
    let mid_input = expected.amounts.get(1).ok_or_else(|| err(MISMATCH))?;
    let intermediate_surplus = expected
        .intermediate_surplus
        .get(USDC)
        .cloned()
        .unwrap_or_else(Amount::zero);
    let mid_delivered = Amount::checked(&mid_input.0 + &intermediate_surplus.0)?;
    let output_surplus = Amount::checked(&expected.amount_out.0 - &plan.min_buy_amount.0)?;
    let mut selector = Keccak::v256();
    selector
        .update(b"execute(bool,address,address,uint256,uint256,uint256,uint256,uint256,uint256)");
    let mut digest = [0; 32];
    selector.finalize(&mut digest);
    let mut data = digest[..4].to_vec();
    data.extend(word(&u8::from(lfj_first).into())?);
    for account in [&ctx.caller, &ctx.recipient] {
        data.extend([0; 12]);
        data.extend(address(account)?);
    }
    for amount in [
        &expected.amount_in,
        mid_input,
        &mid_delivered,
        &plan.min_buy_amount,
        &expected.amount_out,
    ] {
        if !(1..=128).contains(&amount.0.bits()) {
            return Err(err(UNSUPPORTED));
        }
        data.extend(amount.to_be_bytes()?);
    }
    data.extend(word(&((ctx.deadline_ms - 1) / 1000).into())?);
    let mut bound = BoundSwap {
        transaction: Transaction {
            chain_key: ctx.chain_key.clone(),
            from: ctx.caller.clone(),
            to: executor.target.clone(),
            value: Amount::zero(),
            data: format!("0x{}", hex::encode(data)),
        },
        executor: executor.clone(),
        allowance: Allowance {
            token: ctx.sell_token.clone(),
            owner: ctx.caller.clone(),
            spender: executor.target.clone(),
            amount: expected.amount_in.clone(),
        },
        pool_state_hashes,
        max_input: expected.amount_in,
        mid_input: mid_input.clone(),
        mid_delivered,
        intermediate_surplus,
        min_output: plan.min_buy_amount.clone(),
        expected_output: expected.amount_out,
        output_surplus,
        lfj_first,
        plan_hash: plan.plan_hash.clone(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("lfj-v3/1", &bound))?;
    Ok(bound)
}

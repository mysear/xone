//! The two-hop BTC.b/USDT executor has different calldata, deployment pins
//! and return data from the WAVAX/USDC single-pool executor.
use super::{
    address_result, data, digest, err, hash, json, observe, selector, uint_word, word_address,
    Amount, Instant, LfjFees, LfjObservation, Mode, Pool, Result, Route, Rpc, SnapshotRef, Value,
    CHAIN, INVALID, USDC, USDC_IMPL, USDC_IMPL_SHA, ZERO_ADDRESS,
};
use xone_execution_plan::lfj_v3::BoundSwap;

const PAIR: &str = "0x2d8c887a9b691f2b185d76cb3f7408163bc6717d";
const LB_IMPL: &str = "0x3e30fdae04c08fc20fa2fe0cf55c95d99a9c2d8f";
const LB_FACTORY: &str = "0x8e42f2f4101563bf679975178e880fd87d3efd4e";
const BTC: &str = "0x152b9d0fdc40c096757f570a51e494bd4b943e50";
const UNI: &str = "0x804226ca4edb38e7ef56d16d16e92dc3223347a0";
const UNI_SHA: &str = "5036bedd575ba1a1dcf52feb7bf803ccce33d7899d0686ede8b496278ac38795";
const UNI_FACTORY: &str = "0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad";
const UNI_FACTORY_SHA: &str = "8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b";

// Match chain-parser-go/internal/chain/evm/avalanche_token_balance.go.
const HISTORICAL_USDC: &str = "0xa3fa3d254bf6af295b5b22cc6730b04144314890";
const HISTORICAL_SHA: &str = "9626ec2b89d40e38b61b83b02bb7e1fae360a6f714cae2f9f8256e7c0ec7273a";
const USDT: &str = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7";
const USDT_SHA: &str = "f493237b9d26fcb9d47fc3685d30e1e17c8302b5d84071394e77642cfa14cfcb";
const USDT_SLOT: &str = "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc";
const USDT_IMPL: &str = "0xba2a995bd4ab9e605454ccef88169352cd5f75a6";
const USDT_IMPL_SHA: &str = "5506ae021c4f4b3ed2329d8f1c9ebdb93e3cfffeed75f3ae617cf89839af2f70";

// Two V3 code reads, two USDT code reads and two USDT storage reads.
pub(super) const EXTRA_CALLS: usize = 6;

pub(super) async fn check_deployments(rpc: &mut Rpc, usdc: &Value, control: &Value) -> Result<()> {
    if address_result(usdc, HISTORICAL_USDC).is_ok() {
        rpc.code(HISTORICAL_USDC, HISTORICAL_SHA, false).await?;
    } else {
        address_result(usdc, USDC_IMPL)?;
        rpc.code(USDC_IMPL, USDC_IMPL_SHA, false).await?;
    }
    rpc.code(UNI, UNI_SHA, false).await?;
    rpc.code(UNI_FACTORY, UNI_FACTORY_SHA, false).await?;
    rpc.code(USDT, USDT_SHA, false).await?;
    rpc.require_unknown_block("eth_getStorageAt", json!([USDT, USDT_SLOT, control]))
        .await?;
    let implementation = rpc
        .call("eth_getStorageAt", json!([USDT, USDT_SLOT, rpc.anchor]))
        .await?;
    address_result(&implementation, USDT_IMPL)?;
    rpc.code(USDT_IMPL, USDT_IMPL_SHA, false).await
}

/// Check a trusted binding against its own commitment, allowance and ABI.
/// Returns the recipient and expiry. Pool state still needs a separate witness.
pub fn validate_lfj_v3_binding(bound: &BoundSwap, timestamp: u64) -> Result<(String, u64)> {
    let tx = &bound.transaction;
    let auth = &bound.allowance;
    let mut canonical = serde_json::to_value(bound).map_err(|_| err("HASH_ENCODING"))?;
    canonical["binding_hash"] = "".into();
    if tx.chain_key != CHAIN
        || bound.pool_state_hashes.len() != 2
        || [PAIR, UNI]
            .iter()
            .any(|id| !bound.pool_state_hashes.get(*id).is_some_and(|h| digest(h)))
        || !digest(&bound.plan_hash)
        || hash(&("lfj-v3/1", canonical))? != bound.binding_hash
        || !digest(&bound.executor.code_sha256)
        || tx.to != bound.executor.target
        || tx.value != Amount::zero()
        || auth.owner != tx.from
        || auth.spender != tx.to
        || auth.token != if bound.lfj_first { BTC } else { USDT }
        || auth.amount != bound.max_input
    {
        return Err(err(INVALID));
    }
    let exact_out = tx.data.starts_with(&selector(
        "execute(bool,address,address,uint256,uint256,uint256,uint256,uint256,uint256)",
    ));
    if !exact_out
        && !tx.data.starts_with(&selector(
            "executeExactIn(bool,address,address,uint256,uint256,uint256)",
        ))
    {
        return Err(err(INVALID));
    }
    let count = if exact_out { 9 } else { 6 };
    let bytes = data(&json!(tx.data), Some(4 + count * 32))?;
    let word = |i: usize| &bytes[4 + i * 32..4 + (i + 1) * 32];
    let recipient = format!("0x{}", hex::encode(&word(2)[12..]));
    let expiry =
        u64::try_from(Amount::from_be_bytes(word(count - 1))?.0).map_err(|_| err(INVALID))?;
    word_address(&tx.to)?;
    if word(0) != uint_word(u64::from(bound.lfj_first))
        || hex::encode(word(1)) != word_address(&tx.from)?
        || word(2)[..12] != [0; 12]
        || [&tx.from, &tx.to, &recipient].into_iter().any(|a| {
            matches!(
                a.as_str(),
                ZERO_ADDRESS
                    | PAIR
                    | LB_IMPL
                    | LB_FACTORY
                    | BTC
                    | USDC
                    | UNI
                    | UNI_FACTORY
                    | USDT
                    | USDC_IMPL
                    | HISTORICAL_USDC
                    | USDT_IMPL
            )
        })
        || tx.from == tx.to
        || tx.to == recipient
        || word(3) != bound.max_input.to_be_bytes()?
        || word(if exact_out { 6 } else { 4 }) != bound.min_output.to_be_bytes()?
        || expiry < timestamp
        || bound.expected_output < bound.min_output
        || &bound.mid_input.0 + &bound.intermediate_surplus.0 != bound.mid_delivered.0
        || [
            &bound.max_input,
            &bound.mid_input,
            &bound.mid_delivered,
            &bound.min_output,
            &bound.expected_output,
        ]
        .iter()
        .any(|a| !(1..=128).contains(&a.0.bits()))
    {
        return Err(err(INVALID));
    }
    if exact_out {
        if word(4) != bound.mid_input.to_be_bytes()?
            || word(5) != bound.mid_delivered.to_be_bytes()?
            || word(7) != bound.expected_output.to_be_bytes()?
            || &bound.min_output.0 + &bound.output_surplus.0 != bound.expected_output.0
            || (bound.lfj_first && bound.output_surplus != Amount::zero())
            || (!bound.lfj_first && bound.intermediate_surplus != Amount::zero())
        {
            return Err(err(INVALID));
        }
    } else if bound.intermediate_surplus != Amount::zero() || bound.output_surplus != Amount::zero()
    {
        return Err(err(INVALID));
    }
    Ok((recipient, expiry))
}

fn validate<'a>(
    snapshot: &SnapshotRef,
    pools: &'a [Pool],
    bound: &'a BoundSwap,
) -> Result<Route<'a>> {
    let find = |id: &str| {
        let mut matches = pools.iter().filter(|p| p.pool_id == id);
        let pool = matches.next().ok_or_else(|| err(INVALID))?;
        if matches.next().is_some()
            || pool.chain_key != CHAIN
            || pool.token_behavior != "standard"
            || bound.pool_state_hashes.get(id) != Some(&hash(pool)?)
        {
            return Err(err(INVALID));
        }
        Ok(pool)
    };
    let pair = find(PAIR)?;
    let uni = find(UNI)?;
    let state = pair.lfj.as_ref().ok_or_else(|| err(INVALID))?;
    let core = uni.v3.as_ref().ok_or_else(|| err(INVALID))?;
    let block = &snapshot.block;
    let tx = &bound.transaction;
    let auth = &bound.allowance;
    if block.chain_key != CHAIN
        || !block.hash.strip_prefix("0x").is_some_and(digest)
        || !block.parent_hash.strip_prefix("0x").is_some_and(digest)
        || state.block_number != block.number_or_slot
        || state.block_hash != block.hash
        || state.timestamp.checked_mul(1000) != Some(block.timestamp_ms)
        || pair.protocol != xone_domain::lfj::PROFILE
        || pair.token0 != BTC
        || pair.token1 != USDC
        || state.bin_step != 25
        || state.implementation != LB_IMPL
        || state.factory != LB_FACTORY
        || state.code_sha256 != "712bde498a4b8deabffdd9b056f4dae46d749227810c58dc4535b1685e945548"
        || state.implementation_code_sha256
            != "1a2aedfcc079df9cf6a43e9754a0d51725b0e22503e4350c9251643df292aa68"
        || state.factory_code_sha256
            != "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6"
        || state.token0_code_sha256
            != "04c21a87869e6bb763c7295c707de253b07065ff13d659aeff5df235b3c1147b"
        || state.token1_code_sha256
            != "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b"
        || uni.protocol != "uniswap-v3"
        || uni.token0 != USDT
        || uni.token1 != USDC
        || uni.fee_numerator != 100
        || uni.fee_denominator != 1_000_000
        || core.tick_spacing != 1
        || core.code_sha256 != UNI_SHA
        || core.factory != UNI_FACTORY
        || core.factory_code_sha256 != UNI_FACTORY_SHA
    {
        return Err(err(INVALID));
    }
    Ok(Route {
        tx,
        executor_hash: &bound.executor.code_sha256,
        token: &auth.token,
        input: &bound.max_input,
        output: &bound.expected_output,
        surplus: Some(&bound.intermediate_surplus),
        pair,
        state,
        expiry: validate_lfj_v3_binding(bound, state.timestamp)?.1,
    })
}

/// Check a recomputed two-hop binding at its quote block, or pin one
/// latest head and simulate the full unsigned envelope when fees are supplied.
#[allow(clippy::too_many_arguments)]
pub async fn observe_lfj_v3(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    pools: &[Pool],
    bound: &BoundSwap,
    simulate: bool,
    fees: Option<&LfjFees>,
    deadline: Instant,
) -> Result<LfjObservation> {
    let mode = fees.map_or(Mode::Fixed { simulate }, Mode::Latest);
    observe(
        url,
        genesis_hash,
        snapshot,
        validate(snapshot, pools, bound)?,
        mode,
        deadline,
    )
    .await
}

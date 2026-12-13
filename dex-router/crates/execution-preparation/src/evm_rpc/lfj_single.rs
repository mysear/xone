//! Avalanche LFJ v2.1 fixed-block observations. These use one RPC and do
//! not establish mainnet deployment, quote freshness or transaction success.
use super::{
    address_result, data, digest, err, hash, json, pinned_swap_gas_estimate, pinned_swap_head,
    quantity, selector, uint64, uint_word, word_address, Amount, BaseSplitHead, Duration, Instant,
    Pool, Result, Rpc, SecureRandom, Serialize, SnapshotRef, SwapGasEstimate, SwapSimulation,
    SystemRandom, Value,
};
use xone_domain::{lfj::LfjState, singleton::ZERO_ADDRESS};
use xone_execution_plan::lfj_single::BoundSwap;

const CHAIN: &str = "evm:43114";
const PAIR: &str = "0xd446eb1660f766d533beceef890df7a69d26f7d1";
const WAVAX: &str = "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const USDC_SLOT: &str = "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3";
const USDC_IMPL: &str = "0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6";
const USDC_IMPL_SHA: &str = "95d3a9f8c3a69eb15b2ed15821608f8da86dbb0300e3df90833ee1313f11d4d1";
const INVALID: &str = "EVM_RPC_LFJ_BINDING_MISMATCH";
const GAS_LIMIT: u64 = 5_000_000;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LfjObservation {
    pub allowance: Amount,
    pub balance: Amount,
    pub native_balance: Amount,
    pub simulation: Option<SwapSimulation>,
    pub gas_estimate: Option<SwapGasEstimate>,
    pub latest: Option<BaseSplitHead>,
}

// Recheck the actual calldata before using it as an RPC call. The enclosing
// API reconstructs this binding from the cached plan, including its recipient
// and exclusive deadline; a self-consistent digest alone isn't authorization.
fn validate_call(bound: &BoundSwap, timestamp: u64, swap_for_y: bool) -> Result<()> {
    let tx = &bound.transaction;
    let bytes = data(&json!(tx.data), Some(4 + 7 * 32))?;
    let word = |i: usize| &bytes[4 + i * 32..4 + (i + 1) * 32];
    let recipient = format!("0x{}", hex::encode(&word(3)[12..]));
    let expiry = u64::try_from(Amount::from_be_bytes(word(6))?.0).map_err(|_| err(INVALID))?;
    if !tx.data.starts_with(&selector(
        "execute(bool,bool,address,address,uint256,uint256,uint256)",
    )) || word(0) != uint_word(u64::from(bound.exact_out))
        || word(1) != uint_word(u64::from(swap_for_y))
        || hex::encode(word(2)) != word_address(&tx.from)?
        || word(3)[..12] != [0; 12]
        || [&tx.from, &tx.to, &recipient]
            .into_iter()
            .any(|a| matches!(a.as_str(), ZERO_ADDRESS | PAIR | WAVAX | USDC | USDC_IMPL))
        || tx.from == tx.to
        || tx.to == recipient
        || word(4) != bound.max_input.to_be_bytes()?
        || word(5) != bound.min_output.to_be_bytes()?
        || expiry < timestamp
    {
        return Err(err(INVALID));
    }
    Ok(())
}

fn validate<'a>(snapshot: &SnapshotRef, pool: &'a Pool, bound: &BoundSwap) -> Result<&'a LfjState> {
    let state = pool.lfj.as_ref().ok_or_else(|| err(INVALID))?;
    let block = &snapshot.block;
    let tx = &bound.transaction;
    let auth = &bound.allowance;
    let mut canonical = serde_json::to_value(bound).map_err(|_| err("HASH_ENCODING"))?;
    canonical["binding_hash"] = "".into();
    if block.chain_key != CHAIN
        || tx.chain_key != CHAIN
        || pool.chain_key != CHAIN
        || !block.hash.strip_prefix("0x").is_some_and(digest)
        || !block.parent_hash.strip_prefix("0x").is_some_and(digest)
        || state.block_number != block.number_or_slot
        || state.block_hash != block.hash
        || state.timestamp.checked_mul(1000) != Some(block.timestamp_ms)
        || pool.pool_id != PAIR
        || pool.token0 != WAVAX
        || pool.token1 != USDC
        || state.bin_step != 20
        || state.implementation != "0xee5a90098b270596ec35d637b30d908c862c86df"
        || state.factory != "0x8e42f2f4101563bf679975178e880fd87d3efd4e"
        || bound.pool_state_hashes.len() != 1
        || bound.pool_state_hashes.get(PAIR) != Some(&hash(pool)?)
        || !digest(&bound.plan_hash)
        || hash(&("lfj-single/1", canonical))? != bound.binding_hash
        || !digest(&bound.executor.code_sha256)
        || tx.to != bound.executor.target
        || tx.value != Amount::zero()
        || auth.owner != tx.from
        || auth.spender != tx.to
        || !matches!(auth.token.as_str(), WAVAX | USDC)
        || auth.amount != bound.max_input
        || [&bound.max_input, &bound.min_output, &bound.expected_output]
            .iter()
            .any(|v| !(1..=128).contains(&v.0.bits()))
        || bound.expected_output < bound.min_output
        || (bound.exact_out
            && &bound.min_output.0 + &bound.output_surplus.0 != bound.expected_output.0)
        || (!bound.exact_out && bound.output_surplus != Amount::zero())
    {
        return Err(err(INVALID));
    }
    word_address(&tx.to)?;
    validate_call(bound, state.timestamp, auth.token == WAVAX)?;
    Ok(state)
}

fn settlement(
    result: &Value,
    expected_in: &Amount,
    expected_out: &Amount,
) -> Result<SwapSimulation> {
    let raw = data(result, Some(64))?;
    let spent = Amount::from_be_bytes(&raw[..32])?;
    let received = Amount::from_be_bytes(&raw[32..])?;
    if &spent != expected_in || &received != expected_out {
        return Err(err("EVM_RPC_LFJ_SIMULATION_AMOUNT_MISMATCH"));
    }
    Ok(SwapSimulation { spent, received })
}

pub async fn observe_lfj_single(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    pool: &Pool,
    bound: &BoundSwap,
    simulate: bool,
    deadline: Instant,
) -> Result<LfjObservation> {
    let now = Instant::now();
    let deadline = deadline.min(now + Duration::from_secs(5));
    if deadline <= now {
        return Err(err("EVM_RPC_TIMEOUT"));
    }
    if !genesis_hash.strip_prefix("0x").is_some_and(digest) {
        return Err(err(INVALID));
    }
    let state = validate(snapshot, pool, bound)?;
    let tx = &bound.transaction;
    let token = &bound.allowance.token;
    let caller = word_address(&tx.from)?;
    let spender = word_address(&tx.to)?;
    let allowance_data = format!("0xdd62ed3e{caller}{spender}");
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| err("EVM_RPC_CONFIG"))?;
    let mut rpc = Rpc {
        client,
        url: url.into(),
        max_calls: if simulate { 25 } else { 20 },
        bytes_left: 1024 * 1024,
        anchor: json!({"blockHash":snapshot.block.hash, "requireCanonical":true}),
        caller: tx.from.clone(),
        observations: Vec::new(),
    };
    tokio::time::timeout_at(deadline.into(), async {
        if uint64(&rpc.call("eth_chainId", json!([])).await?)? != 43114 {
            return Err(err("EVM_RPC_WRONG_CHAIN"));
        }
        let genesis = rpc.call("eth_getBlockByNumber", json!(["0x0",false])).await?;
        if genesis["hash"] != genesis_hash || uint64(&genesis["number"])? != 0 {
            return Err(err("EVM_RPC_WRONG_GENESIS"));
        }
        let header = rpc.header(snapshot).await?;
        if let Some(ms) = header.get("timestampMilliseconds") {
            if uint64(ms)? / 1000 != state.timestamp {return Err(err("EVM_RPC_BLOCK_CHANGED"));}
        }
        let mut random = [0;32];
        SystemRandom::new().fill(&mut random).map_err(|_|err("EVM_RPC_CONTROL_ENTROPY"))?;
        let control = json!({"blockHash":format!("0x{}",hex::encode(random)), "requireCanonical":true});
        for (method, params) in [
            ("eth_getCode",json!([tx.to,control])),
            ("eth_call",json!([{"from":tx.from,"to":token,"data":allowance_data},control])),
            ("eth_getBalance",json!([tx.from,control])),
        ] {
            rpc.require_unknown_block(method,params).await?;
        }
        rpc.code(&tx.to,&bound.executor.code_sha256,false).await?;
        rpc.code(&tx.from,"",true).await?;
        for (address, code_hash) in [
            (PAIR,&state.code_sha256),
            (state.implementation.as_str(),&state.implementation_code_sha256),
            (state.factory.as_str(),&state.factory_code_sha256),
            (WAVAX,&state.token0_code_sha256),
            (USDC,&state.token1_code_sha256),
        ] {
            rpc.code(address,code_hash,false).await?;
        }
        // USDC's proxy bytecode can remain unchanged across upgrades.
        rpc.require_unknown_block("eth_getStorageAt",json!([USDC,USDC_SLOT,control])).await?;
        let implementation = rpc.call("eth_getStorageAt",json!([USDC,USDC_SLOT,rpc.anchor])).await?;
        address_result(&implementation,USDC_IMPL)?;
        rpc.code(USDC_IMPL,USDC_IMPL_SHA,false).await?;
        let allowance = Amount::from_be_bytes(&data(&rpc.contract(token,&allowance_data).await?,Some(32))?)?;
        let balance = Amount::from_be_bytes(&data(&rpc.contract(token,&format!("0x70a08231{caller}")).await?,Some(32))?)?;
        let native_balance = quantity(&rpc.call("eth_getBalance",json!([tx.from,rpc.anchor])).await?)?;
        let mut observation = LfjObservation {
            allowance,balance,native_balance,simulation:None,gas_estimate:None,latest:None,
        };
        if simulate {
            if observation.allowance >= bound.max_input && observation.balance >= bound.max_input {
                let call = json!({"from":tx.from,"to":tx.to,"data":tx.data,"value":"0x0","gas":format!("0x{GAS_LIMIT:x}")});
                rpc.require_unknown_block("eth_call",json!([call,control])).await?;
                let result = rpc.call("eth_call",json!([call,rpc.anchor])).await?;
                observation.simulation = Some(settlement(&result,&bound.max_input,&bound.expected_output)?);
                let remaining = deadline.saturating_duration_since(Instant::now());
                observation.gas_estimate = tokio::time::timeout(
                    (remaining / 2).min(Duration::from_secs(1)),
                    pinned_swap_gas_estimate(&mut rpc,&call,&header,snapshot,&control),
                ).await.ok().flatten();
            }
            observation.latest = Some(pinned_swap_head(&mut rpc,&header,snapshot).await?);
        }
        let after = rpc.header(snapshot).await?;
        if ["stateRoot","baseFeePerGas","gasLimit","timestampMilliseconds"].iter()
            .any(|key| after[*key] != header[*key]) {
            return Err(err("EVM_RPC_BLOCK_CHANGED"));
        }
        Ok(observation)
    }).await.map_err(|_|err("EVM_RPC_TIMEOUT"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_execution_plan::{
        lfj_single::{Allowance, Executor},
        Transaction,
    };

    #[test]
    fn exact_out_requires_the_full_rounded_delivery_and_exact_spend() {
        let input: Amount = "134".parse().unwrap();
        let output: Amount = "16343038735308".parse().unwrap();
        let wire = |spent: u64, received: u64| json!(format!("0x{spent:064x}{received:064x}"));
        let result = settlement(&wire(134, 16343038735308), &input, &output).unwrap();
        assert_eq!(result.received, output);
        for changed in [
            wire(134, 16343038735307),
            wire(135, 16343038735308),
            wire(134, 16343038735309),
            json!(format!("0x{}", "00".repeat(65))),
        ] {
            assert!(settlement(&changed, &input, &output).is_err());
        }
    }

    #[test]
    fn encoded_input_direction_owner_and_deadline_are_checked_before_rpc() {
        let caller = format!("0x{}", "11".repeat(20));
        let target = format!("0x{}", "22".repeat(20));
        let mut call = selector("execute(bool,bool,address,address,uint256,uint256,uint256)");
        for word in [
            uint_word(1),
            uint_word(0),
            {
                let mut address = [0; 32];
                address[12..].fill(0x11);
                address
            },
            uint_word(99),
            uint_word(134),
            uint_word(16343038735307),
            uint_word(80),
        ] {
            call.push_str(&hex::encode(word));
        }
        let mut bound = BoundSwap {
            transaction: Transaction {
                chain_key: CHAIN.into(),
                from: caller.clone(),
                to: target.clone(),
                value: Amount::zero(),
                data: call.clone(),
            },
            executor: Executor {
                target: target.clone(),
                code_sha256: "ab".repeat(32),
            },
            allowance: Allowance {
                token: USDC.into(),
                owner: caller,
                spender: target,
                amount: "134".parse().unwrap(),
            },
            pool_state_hashes: Default::default(),
            min_output: "16343038735307".parse().unwrap(),
            max_input: "134".parse().unwrap(),
            expected_output: "16343038735308".parse().unwrap(),
            output_surplus: "1".parse().unwrap(),
            exact_out: true,
            plan_hash: "cd".repeat(32),
            binding_hash: String::new(),
        };
        validate_call(&bound, 80, false).unwrap();
        assert!(validate_call(&bound, 81, false).is_err());
        assert!(validate_call(&bound, 80, true).is_err());
        for index in 0..7 {
            let offset = 10 + index * 64;
            bound.transaction.data = call.clone();
            bound
                .transaction
                .data
                .replace_range(offset..offset + 2, "ff");
            assert!(validate_call(&bound, 80, false).is_err());
        }
    }
}

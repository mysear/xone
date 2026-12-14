//! Avalanche LFJ v2.1 fixed-block and latest-head observations. These use one RPC and do
//! not establish mainnet deployment, quote freshness or transaction success.
pub use super::BaseSplitFees as LfjFees;
use super::{
    address_result, data, digest, err, hash, json, pinned_swap_gas_estimate, pinned_swap_head,
    pinned_swap_header, quantity, selector, uint64, uint_word, word_address, Amount, BaseSplitHead,
    Duration, Instant, Pool, Result, Rpc, SecureRandom, Serialize, SnapshotRef, SwapGasEstimate,
    SwapSimulation, SystemRandom, Value,
};
use crate::{
    evm::{self, decimal_u64, Eip1559Transaction},
    evm_native_cost,
};
use xone_domain::{lfj::LfjState, singleton::ZERO_ADDRESS};
use xone_execution_plan::{lfj_single::BoundSwap, Transaction};

mod mixed;
pub use mixed::{observe_lfj_v3, validate_lfj_v3_binding};

const CHAIN: &str = "evm:43114";
const GRANITE: u64 = 1_763_568_000;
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub intermediate_surplus: Option<Amount>,
    pub gas_estimate: Option<SwapGasEstimate>,
    pub latest: Option<BaseSplitHead>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preflight: Option<LfjPreflight>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LfjPreflight {
    pub unsigned_transaction: String,
    #[serde(with = "decimal_u64")]
    pub nonce: u64,
    #[serde(with = "decimal_u64")]
    pub gas_limit: u64,
    pub max_fee_per_gas: Amount,
    pub max_priority_fee_per_gas: Amount,
    pub base_fee: Amount,
    pub priority_fee: Amount,
    pub total_fee: Amount,
    pub maximum_funding: Amount,
}

fn estimate(tx: Eip1559Transaction, gas: &SwapGasEstimate) -> Result<LfjPreflight> {
    let cost = evm_native_cost::measured_native_cost(
        gas.gas_units,
        tx.gas_limit,
        &gas.base_fee_per_gas,
        &tx.max_fee_per_gas,
        Some(&tx.max_priority_fee_per_gas),
    )?;
    Ok(LfjPreflight {
        unsigned_transaction: evm::unsigned(&tx)?,
        nonce: tx.nonce,
        gas_limit: tx.gas_limit,
        max_fee_per_gas: tx.max_fee_per_gas,
        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
        base_fee: cost.base_fee_burned,
        priority_fee: cost.priority_fee_paid,
        total_fee: cost.execution_fee,
        maximum_funding: cost.gas_limit_reserve,
    })
}

async fn pending_nonce(rpc: &mut Rpc) -> Result<u64> {
    uint64(
        &rpc.call("eth_getTransactionCount", json!([rpc.caller, "pending"]))
            .await?,
    )
}

fn validate_fee_limits(fees: &LfjFees, tx: &Transaction, header: &Value) -> Result<()> {
    if fees.gas_limit < evm::intrinsic_gas_lower_bound(&tx.data)?
        || fees.gas_limit > GAS_LIMIT.min(uint64(&header["gasLimit"])?)
        || fees.max_priority_fee_per_gas > fees.max_fee_per_gas
        || fees.max_fee_per_gas < quantity(&header["baseFeePerGas"])?
    {
        return Err(err("LFJ_FEE_LIMIT"));
    }
    Ok(())
}

async fn envelope(
    rpc: &mut Rpc,
    fees: &LfjFees,
    tx: &Transaction,
    control: &Value,
    native: &Amount,
) -> Result<Eip1559Transaction> {
    if native < &evm_native_cost::reserve(fees.gas_limit, &fees.max_fee_per_gas)? {
        return Err(err("LFJ_FUNDING_REQUIRED"));
    }
    rpc.require_unknown_block("eth_getTransactionCount", json!([tx.from, control]))
        .await?;
    let nonce = uint64(
        &rpc.call("eth_getTransactionCount", json!([tx.from, rpc.anchor]))
            .await?,
    )?;
    if nonce == u64::MAX {
        return Err(err("LFJ_NONCE_EXHAUSTED"));
    }
    if pending_nonce(rpc).await? != nonce {
        return Err(err("EVM_RPC_PENDING_TRANSACTIONS"));
    }
    Ok(fees.envelope(43114, tx, nonce))
}

fn block_time(header: &Value) -> Result<u64> {
    let seconds = uint64(&header["timestamp"])?;
    if let Some(value) = header.get("timestampMilliseconds") {
        let ms = uint64(value)?;
        if ms / 1000 != seconds {
            return Err(err("EVM_RPC_BLOCK_CHANGED"));
        }
        return Ok(ms);
    }
    // Granite headers commit to milliseconds. Rounding down can admit an
    // expired quote during its last second.
    if seconds >= GRANITE {
        return Err(err("EVM_RPC_BLOCK_CHANGED"));
    }
    Ok(seconds * 1000)
}

fn unchanged(before: &Value, after: &Value) -> Result<()> {
    if [
        "number",
        "hash",
        "parentHash",
        "stateRoot",
        "baseFeePerGas",
        "gasLimit",
        "timestamp",
        "timestampMilliseconds",
    ]
    .iter()
    .any(|key| after[*key] != before[*key])
    {
        return Err(err("EVM_RPC_BLOCK_CHANGED"));
    }
    Ok(())
}

// Recheck the actual calldata before using it as an RPC call. The enclosing
// API reconstructs this binding from the cached plan, including its recipient
// and exclusive deadline; a self-consistent digest alone isn't authorization.
fn validate_call(bound: &BoundSwap, timestamp: u64, swap_for_y: bool) -> Result<u64> {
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
    Ok(expiry)
}

// Only validation of a freshly bound plan may construct this view. The
// observation code shares all head, balance, nonce and gas checks.
struct Route<'a> {
    tx: &'a Transaction,
    executor_hash: &'a str,
    token: &'a str,
    input: &'a Amount,
    output: &'a Amount,
    // The mixed executor always returns a third word, including zero.
    // Only a single-pool call has no intermediate asset.
    surplus: Option<&'a Amount>,
    pair: &'a Pool,
    state: &'a LfjState,
    expiry: u64,
}

fn validate<'a>(snapshot: &SnapshotRef, pool: &'a Pool, bound: &'a BoundSwap) -> Result<Route<'a>> {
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
    let expiry = validate_call(bound, state.timestamp, auth.token == WAVAX)?;
    Ok(Route {
        tx,
        executor_hash: &bound.executor.code_sha256,
        token: &auth.token,
        input: &bound.max_input,
        output: &bound.expected_output,
        surplus: None,
        pair: pool,
        state,
        expiry,
    })
}

fn settlement(
    result: &Value,
    expected_in: &Amount,
    expected_out: &Amount,
    expected_surplus: Option<&Amount>,
) -> Result<(SwapSimulation, Option<Amount>)> {
    let raw = data(
        result,
        Some(if expected_surplus.is_some() { 96 } else { 64 }),
    )?;
    let spent = Amount::from_be_bytes(&raw[..32])?;
    let received = Amount::from_be_bytes(&raw[32..64])?;
    let surplus = expected_surplus
        .map(|_| Amount::from_be_bytes(&raw[64..]))
        .transpose()?;
    if &spent != expected_in || &received != expected_out || surplus.as_ref() != expected_surplus {
        return Err(err("EVM_RPC_LFJ_SIMULATION_AMOUNT_MISMATCH"));
    }
    Ok((SwapSimulation { spent, received }, surplus))
}

pub enum Mode<'a> {
    Fixed {
        simulate: bool,
    },
    Latest(&'a LfjFees),
    /// Report insufficient sell balance or allowance at the canonical head
    /// without constructing an envelope. All other latest checks stay strict.
    Preflight(&'a LfjFees),
}

pub async fn observe_lfj_single(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    pool: &Pool,
    bound: &BoundSwap,
    mode: Mode<'_>,
    deadline: Instant,
) -> Result<LfjObservation> {
    observe(
        url,
        genesis_hash,
        snapshot,
        validate(snapshot, pool, bound)?,
        mode,
        deadline,
    )
    .await
}

async fn observe(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    route: Route<'_>,
    mode: Mode<'_>,
    deadline: Instant,
) -> Result<LfjObservation> {
    let (simulate, fees, max_calls) = match mode {
        Mode::Fixed { simulate } => (simulate, None, if simulate { 25 } else { 20 }),
        Mode::Latest(fees) | Mode::Preflight(fees) => (true, Some(fees), 31),
    };
    let now = Instant::now();
    let deadline = deadline.min(now + Duration::from_secs(5));
    if deadline <= now {
        return Err(err("EVM_RPC_TIMEOUT"));
    }
    if !genesis_hash.strip_prefix("0x").is_some_and(digest) {
        return Err(err(INVALID));
    }
    let Route {
        tx,
        executor_hash,
        token,
        input,
        output,
        surplus,
        pair,
        state,
        expiry,
    } = route;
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
        max_calls: max_calls
            + if surplus.is_some() {
                mixed::EXTRA_CALLS
            } else {
                0
            },
        bytes_left: 1024 * 1024,
        anchor: json!({"blockHash":snapshot.block.hash, "requireCanonical":true}),
        caller: tx.from.clone(),
        observations: Vec::new(),
    };
    let operation = async {
        if uint64(&rpc.call("eth_chainId", json!([])).await?)? != 43114 {
            return Err(err("EVM_RPC_WRONG_CHAIN"));
        }
        let genesis = rpc
            .call("eth_getBlockByNumber", json!(["0x0", false]))
            .await?;
        if genesis["hash"] != genesis_hash || uint64(&genesis["number"])? != 0 {
            return Err(err("EVM_RPC_WRONG_GENESIS"));
        }
        let original = rpc.header(snapshot).await?;
        let original_time = block_time(&original)?;
        let latest = if fees.is_some() {
            let (head, header) = pinned_swap_header(&mut rpc, &original, snapshot).await?;
            let time = block_time(&header)?;
            if time < original_time
                || ["parentHash", "stateRoot"].iter().any(|key| {
                    !header[*key]
                        .as_str()
                        .and_then(|s| s.strip_prefix("0x"))
                        .is_some_and(digest)
                })
            {
                return Err(err("EVM_RPC_BLOCK_CHANGED"));
            }
            if time / 1000 > expiry {
                return Err(err("QUOTE_EXPIRED"));
            }
            let canonical = rpc
                .call("eth_getBlockByNumber", json!([header["number"], false]))
                .await?;
            unchanged(&header, &canonical)?;
            rpc.anchor = json!({"blockHash":head.hash,"requireCanonical":true});
            Some((head, header))
        } else {
            None
        };
        let header = latest.as_ref().map_or(&original, |(_, header)| header);
        let mut random = [0; 32];
        SystemRandom::new()
            .fill(&mut random)
            .map_err(|_| err("EVM_RPC_CONTROL_ENTROPY"))?;
        let control =
            json!({"blockHash":format!("0x{}",hex::encode(random)), "requireCanonical":true});
        for (method, params) in [
            ("eth_getCode", json!([tx.to, control])),
            (
                "eth_call",
                json!([{"from":tx.from,"to":token,"data":allowance_data},control]),
            ),
            ("eth_getBalance", json!([tx.from, control])),
        ] {
            rpc.require_unknown_block(method, params).await?;
        }
        rpc.code(&tx.to, executor_hash, false).await?;
        rpc.code(&tx.from, "", true).await?;
        for (address, code_hash) in [
            (pair.pool_id.as_str(), &state.code_sha256),
            (
                state.implementation.as_str(),
                &state.implementation_code_sha256,
            ),
            (state.factory.as_str(), &state.factory_code_sha256),
            (pair.token0.as_str(), &state.token0_code_sha256),
            (USDC, &state.token1_code_sha256),
        ] {
            rpc.code(address, code_hash, false).await?;
        }
        // USDC's proxy bytecode can remain unchanged across upgrades.
        rpc.require_unknown_block("eth_getStorageAt", json!([USDC, USDC_SLOT, control]))
            .await?;
        let implementation = rpc
            .call("eth_getStorageAt", json!([USDC, USDC_SLOT, rpc.anchor]))
            .await?;
        if surplus.is_some() {
            mixed::check_deployments(&mut rpc, &implementation, &control).await?;
        } else {
            address_result(&implementation, USDC_IMPL)?;
            rpc.code(USDC_IMPL, USDC_IMPL_SHA, false).await?;
        }
        let allowance = Amount::from_be_bytes(&data(
            &rpc.contract(token, &allowance_data).await?,
            Some(32),
        )?)?;
        let balance = Amount::from_be_bytes(&data(
            &rpc.contract(token, &format!("0x70a08231{caller}")).await?,
            Some(32),
        )?)?;
        let native_balance = quantity(
            &rpc.call("eth_getBalance", json!([tx.from, rpc.anchor]))
                .await?,
        )?;
        let mut observation = LfjObservation {
            allowance,
            balance,
            native_balance,
            simulation: None,
            intermediate_surplus: None,
            gas_estimate: None,
            latest: None,
            preflight: None,
        };
        if simulate {
            let funded = &observation.allowance >= input && &observation.balance >= input;
            if !funded && matches!(mode, Mode::Latest(_)) {
                return Err(err("LFJ_FUNDING_REQUIRED"));
            }
            if let Some(fees) = fees {
                validate_fee_limits(fees, tx, header)?;
            }
            if funded {
                let transaction = match fees {
                    Some(fees) => Some(
                        envelope(&mut rpc, fees, tx, &control, &observation.native_balance).await?,
                    ),
                    None => None,
                };
                let call = match &transaction {
                    Some(tx) => tx.rpc_parameters(),
                    None => {
                        json!({"from":tx.from,"to":tx.to,"data":tx.data,"value":"0x0","gas":format!("0x{GAS_LIMIT:x}")})
                    }
                };
                rpc.require_unknown_block("eth_call", json!([call, control]))
                    .await?;
                let result = rpc.call("eth_call", json!([call, rpc.anchor])).await?;
                let (swap, returned) = settlement(&result, input, output, surplus)?;
                observation.simulation = Some(swap);
                observation.intermediate_surplus = returned;
                let remaining = deadline.saturating_duration_since(Instant::now());
                observation.gas_estimate = tokio::time::timeout(
                    (remaining / 2).min(Duration::from_secs(1)),
                    pinned_swap_gas_estimate(&mut rpc, &call, header, &control),
                )
                .await
                .ok()
                .flatten();
                if let Some(tx) = transaction {
                    let gas = observation
                        .gas_estimate
                        .as_ref()
                        .ok_or_else(|| err("LFJ_GAS_UNAVAILABLE"))?;
                    observation.preflight = Some(estimate(tx, gas)?);
                }
            }
            observation.latest = Some(match latest {
                Some((head, header)) => {
                    unchanged(
                        &header,
                        &rpc.call("eth_getBlockByNumber", json!(["latest", false]))
                            .await?,
                    )?;
                    head
                }
                None => pinned_swap_head(&mut rpc, &original, snapshot).await?,
            });
        }
        unchanged(&original, &rpc.header(snapshot).await?)?;
        if let Some(preflight) = &observation.preflight {
            if pending_nonce(&mut rpc).await? != preflight.nonce {
                return Err(err("PREPARATION_EVM_NONCE_CHANGED"));
            }
        }
        Ok(observation)
    };
    tokio::time::timeout_at(deadline.into(), operation)
        .await
        .map_err(|_| err("EVM_RPC_TIMEOUT"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_execution_plan::{
        lfj_single::{Allowance, Executor},
        Transaction,
    };

    #[test]
    fn latest_fee_estimate_caps_tip_and_keeps_admission_reserve_separate() {
        let fees = LfjFees {
            gas_limit: 600_000,
            max_fee_per_gas: "10".parse().unwrap(),
            max_priority_fee_per_gas: "5".parse().unwrap(),
        };
        let tx = Transaction {
            chain_key: CHAIN.into(),
            from: format!("0x{}", "11".repeat(20)),
            to: format!("0x{}", "22".repeat(20)),
            value: Amount::zero(),
            data: "0x12345678".into(),
        };
        let mut gas = SwapGasEstimate {
            block_hash: format!("0x{}", "ab".repeat(32)),
            gas_units: 500_000,
            base_fee_per_gas: "8".parse().unwrap(),
            estimated_base_fee: "4000000".parse().unwrap(),
        };
        let envelope = || fees.envelope(43114, &tx, u64::MAX - 1);
        let estimate_json = json!(estimate(envelope(), &gas).unwrap());
        assert_eq!(estimate_json["nonce"], (u64::MAX - 1).to_string());
        assert_eq!(estimate_json["gasLimit"], "600000");
        assert_eq!(estimate_json["baseFee"], "4000000");
        assert_eq!(estimate_json["priorityFee"], "1000000");
        assert_eq!(estimate_json["totalFee"], "5000000");
        assert_eq!(estimate_json["maximumFunding"], "6000000");
        gas.gas_units = 600_001;
        assert!(estimate(envelope(), &gas).is_err());
        gas.gas_units = 500_000;
        gas.base_fee_per_gas = "11".parse().unwrap();
        assert!(estimate(envelope(), &gas).is_err());
    }

    #[test]
    fn avalanche_granite_requires_milliseconds_at_activation() {
        let mut header = json!({"timestamp":format!("0x{:x}", GRANITE - 1)});
        assert_eq!(block_time(&header).unwrap(), (GRANITE - 1) * 1000);
        for seconds in [GRANITE, GRANITE + 1] {
            header = json!({"timestamp":format!("0x{seconds:x}")});
            assert!(block_time(&header).is_err());
            let ms = seconds * 1000 + 999;
            header["timestampMilliseconds"] = json!(format!("0x{ms:x}"));
            assert_eq!(block_time(&header).unwrap(), ms);
        }
    }

    #[test]
    fn avalanche_millisecond_timestamp_must_match_seconds_and_stay_stable() {
        let mut header = json!({"timestamp":"0x1","timestampMilliseconds":"0x7cf"});
        assert_eq!(block_time(&header).unwrap(), 1999);
        let original = header.clone();
        header["timestampMilliseconds"] = json!("0x7ce");
        assert!(unchanged(&original, &header).is_err());
        header["timestampMilliseconds"] = json!("0x7d0");
        assert!(block_time(&header).is_err());
        assert!(block_time(&json!({"timestamp":"0xffffffffffffffff"})).is_err());
    }

    #[test]
    fn exact_out_requires_the_full_rounded_delivery_and_exact_spend() {
        let input: Amount = "134".parse().unwrap();
        let output: Amount = "16343038735308".parse().unwrap();
        let wire = |spent: u64, received: u64| json!(format!("0x{spent:064x}{received:064x}"));
        let (result, _) = settlement(&wire(134, 16343038735308), &input, &output, None).unwrap();
        assert_eq!(result.received, output);
        for changed in [
            wire(134, 16343038735307),
            wire(135, 16343038735308),
            wire(134, 16343038735309),
            json!(format!("0x{}", "00".repeat(65))),
        ] {
            assert!(settlement(&changed, &input, &output, None).is_err());
        }
    }

    #[test]
    fn mixed_refund_is_a_required_separate_return_word() {
        let input: Amount = "3315".parse().unwrap();
        let output: Amount = "1000000".parse().unwrap();
        let refund: Amount = "239".parse().unwrap();
        let prefix = format!("0x{:064x}{:064x}", 3315, 1_000_000);
        let wire = |n: u64| json!(format!("{prefix}{n:064x}"));
        let check = |v: &Value| settlement(v, &input, &output, Some(&refund));
        assert_eq!(check(&wire(239)).unwrap().1, Some(refund.clone()));
        assert!(check(&json!(prefix)).is_err());
        assert!(check(&wire(238)).is_err());
        assert!(check(&wire(240)).is_err());
        assert!(settlement(&wire(0), &input, &output, None).is_err());
        assert!(settlement(&wire(0), &input, &output, Some(&Amount::zero())).is_ok());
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

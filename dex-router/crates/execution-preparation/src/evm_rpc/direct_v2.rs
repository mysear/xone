//! DirectV2Swap preflight only. The permission set is operator supplied, never
//! inferred from the quote. OP reserves use the oracle at the quoted block.
use super::base_split_fees::{l1_calldata, oracle, GAS_PRICE_ORACLE};
use super::*;
use xone_execution_plan::{
    direct_v2::{bind, Executor},
    ordered_v2::SplitPlan,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub url: String,
    pub genesis_hash: String,
    pub executor: Executor,
    pub token_code_sha256: BTreeMap<String, String>,
    /// Only explicitly reviewed token runtimes may keep a max approval.
    #[serde(default)]
    pub max_allowance_code_sha256: BTreeMap<String, String>,
    pub pool_code_sha256: BTreeMap<String, String>,
    pub factory_code_sha256: String,
    pub op_oracle_code_sha256: Option<String>,
}

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AllowanceMode {
    Decrement,
    PreserveMax,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AllowancePolicy {
    pub token: String,
    pub code_sha256: String,
    pub mode: AllowanceMode,
}

const POLICY_ERROR: &str = "EVM_RPC_ALLOWANCE_POLICY";

// Base 63,180,533. The proxy runtime alone does not identify the code
// handling transfers. These checks also apply when receipt layouts are absent.
const BASE_USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const BASE_USDC_SHA: &str = "98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607";
const BASE_WETH: &str = "0x4200000000000000000000000000000000000006";
const BASE_WETH_SHA: &str = "667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735";
const IMPLEMENTATION_SLOT: &str =
    "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3";
const IMPLEMENTATION: &str = "0x2ce6311ddae708829bc0784c967b7d77d19fd779";
const IMPLEMENTATION_SHA: &str = "dcb3b7ca28662970d0a7cdad420e529fb837d7bf8a246b1a680c20e153db79e8";
const OP_USDC: &str = "0x0b2c639c533813f4aa9d7837caf62653d097ff85";
const OP_USDC_SHA: &str = "82b9f5bf79f2088c128f6881cad81e6d0996ddf79289b2bde7186fe2e55113aa";
const OP_IMPLEMENTATION: &str = "0xded3b9a8dbedc2f9cb725b55d0e686a81e6d06dc";
const OP_IMPLEMENTATION_SHA: &str =
    "56bcfc1eb945d424ca7645b9f39728d73b70c204090a74aab4a66f41c8a0edea";
const OP_WETH_SHA: &str = "8d75f3282b593592820b73745d79e2efb2dd9e7cf802bafac540f0d07d0caaa6";
const BSC_USDT: &str = "0x55d398326f99059ff775485246999027b3197955";
const BSC_USDT_SHA: &str = "a5a6d887c581c25cba4104e4281a530044ba59d718e62cdaa80ef89900299d50";
const BSC_WBNB: &str = "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c";
const BSC_WBNB_SHA: &str = "e96eee25c3a063ffcfbe4ae2aa2c44e5c99ddf236adb7828676f6fd7f8605742";

fn admitted_runtime(chain: u64, token: &str, pin: &str) -> bool {
    match (chain, token) {
        (8453, BASE_USDC) => pin == BASE_USDC_SHA,
        (8453, BASE_WETH) => pin == BASE_WETH_SHA,
        // Do not apply archived OP/BSC behaviour to other operator-pinned
        // runtimes. Conversely these exact pins are deployment-specific.
        _ => match pin {
            BASE_USDC_SHA => false,
            OP_USDC_SHA => chain == 10 && token == OP_USDC,
            OP_WETH_SHA => chain == 10 && token == BASE_WETH,
            BSC_USDT_SHA => chain == 56 && token == BSC_USDT,
            BSC_WBNB_SHA => chain == 56 && token == BSC_WBNB,
            _ => true,
        },
    }
}

async fn verify_usdc(
    rpc: &mut Rpc,
    control: &Value,
    token: &str,
    implementation: &str,
    pin: &str,
) -> Result<()> {
    rpc.require_unknown_block(
        "eth_getStorageAt",
        json!([token, IMPLEMENTATION_SLOT, control]),
    )
    .await?;
    let word = rpc
        .call(
            "eth_getStorageAt",
            json!([token, IMPLEMENTATION_SLOT, rpc.anchor]),
        )
        .await?;
    address_result(&word, implementation)?;
    rpc.require_unknown_block("eth_getCode", json!([implementation, control]))
        .await?;
    rpc.code(implementation, pin, false).await
}

fn valid_pin(token: &str, pin: &str) -> bool {
    xone_domain::protocols::validate_address(token).is_ok()
        && token[2..].bytes().any(|b| b != b'0')
        && digest(pin)
}

impl AllowancePolicy {
    /// The original preparation commitment authenticates the operator's choice.
    pub fn validate(&self, sell_token: &str) -> Result<()> {
        if self.token != sell_token || !valid_pin(&self.token, &self.code_sha256) {
            return Err(err(POLICY_ERROR));
        }
        Ok(())
    }

    /// Call after binding the sold token. Only an unlimited approval exposes
    /// the difference between the two archived transferFrom behaviours.
    pub fn validate_funding(&self, chain_id: u64, allowance: &Amount) -> Result<()> {
        if !admitted_runtime(chain_id, &self.token, &self.code_sha256) {
            return Err(err(POLICY_ERROR));
        }
        let expected = match (chain_id, self.code_sha256.as_str()) {
            (8453, BASE_WETH_SHA) if self.token == BASE_WETH => AllowanceMode::PreserveMax,
            (10, OP_WETH_SHA) | (56, BSC_WBNB_SHA) => AllowanceMode::PreserveMax,
            (8453, BASE_USDC_SHA) | (10, OP_USDC_SHA) | (56, BSC_USDT_SHA) => {
                AllowanceMode::Decrement
            }
            _ => return Ok(()),
        };
        if self.mode != expected && allowance.to_be_bytes()? == [0xff; 32] {
            return Err(err(POLICY_ERROR));
        }
        Ok(())
    }

    /// This pinned USDT implementation emits Approval after the input transfer.
    pub fn emits_transfer_from_approval(&self, chain_id: u64) -> bool {
        chain_id == 56 && self.token == BSC_USDT && self.code_sha256 == BSC_USDT_SHA
    }
}

impl Config {
    fn allowance_policy(&self, sell_token: &str) -> Result<AllowancePolicy> {
        for (token, pin) in &self.max_allowance_code_sha256 {
            if !valid_pin(token, pin) || self.token_code_sha256.get(token) != Some(pin) {
                return Err(err(POLICY_ERROR));
            }
        }
        let pin = self
            .token_code_sha256
            .get(sell_token)
            .filter(|pin| digest(pin))
            .ok_or_else(|| err("EVM_RPC_TOKEN_NOT_ADMITTED"))?;
        let policy = AllowancePolicy {
            token: sell_token.into(),
            code_sha256: pin.clone(),
            mode: if self.max_allowance_code_sha256.contains_key(sell_token) {
                AllowanceMode::PreserveMax
            } else {
                AllowanceMode::Decrement
            },
        };
        policy.validate(sell_token)?;
        Ok(policy)
    }
}

fn commit(mut result: Value, policy: &AllowancePolicy) -> Result<Value> {
    result
        .as_object_mut()
        .ok_or_else(|| err("HASH_ENCODING"))?
        .remove("preparation_hash");
    result["allowance_policy"] = json!(policy);
    result["preparation_hash"] = hash(&result)?.into();
    Ok(result)
}

fn oracle_pin(config: &Config) -> Result<Option<&str>> {
    match (
        config.executor.chain_key.as_str(),
        config.op_oracle_code_sha256.as_deref(),
    ) {
        ("evm:56", None) => Ok(None),
        ("evm:10" | "evm:8453", Some(pin)) if digest(pin) => Ok(Some(pin)),
        _ => Err(err("EVM_RPC_CONFIG")),
    }
}

// Called only for a prepared unsigned envelope. Use the limit, not measured
// gas, and reserve the L1 upper bound rather than the point estimate.
fn apply_op_fees(
    mut component: evm::Preparation,
    fees: &FeeContext,
    native: &Amount,
    oracle_code_sha256: &str,
    l1_data_fee: Amount,
    l1_fee_upper_bound: Amount,
    operator_fee: Amount,
) -> Result<Value> {
    if l1_fee_upper_bound < l1_data_fee {
        return Err(err("EVM_RPC_L1_FEE_BOUND"));
    }
    let execution_reserve = component.max_network_fee;
    let total = Amount::checked(&execution_reserve.0 + &l1_fee_upper_bound.0 + &operator_fee.0)?;
    if total > fees.max_network_fee {
        return Err(err("PREPARATION_EVM_FEE_BUDGET"));
    }
    if native < &total {
        component.ready = false;
        component
            .blockers
            .push("INSUFFICIENT_EVM_FEE_BALANCE".into());
        component.transaction = None;
        component.rpc_transaction = None;
        component.unsigned_transaction = None;
    }
    component.max_network_fee = total;
    let mut result = serde_json::to_value(component).map_err(|_| err("HASH_ENCODING"))?;
    result["op_fees"] = json!({
        "execution_reserve": execution_reserve,
        "l1_data_fee": l1_data_fee,
        "l1_fee_upper_bound": l1_fee_upper_bound,
        "operator_fee": operator_fee,
        "total_reserve": result["max_network_fee"],
        "oracle_code_sha256": oracle_code_sha256,
        "fee_context_hash": hash(fees)?,
    });
    Ok(result)
}

async fn reserve_op_fees(
    rpc: &mut Rpc,
    control: &Value,
    component: evm::Preparation,
    fees: &FeeContext,
    native: &Amount,
    pin: &str,
) -> Result<Value> {
    rpc.require_unknown_block("eth_getCode", json!([GAS_PRICE_ORACLE, control]))
        .await?;
    rpc.code(GAS_PRICE_ORACLE, pin, false).await?;
    let wire = component
        .unsigned_transaction
        .as_deref()
        .ok_or_else(|| err("PREPARATION_EVM_TRANSACTION_BINDING"))?;
    let (calldata, length) = l1_calldata(wire);
    let start = rpc.observations.len();
    let estimate = oracle(rpc, calldata, control).await?;
    let end = rpc.observations.len();
    let upper = oracle(
        rpc,
        format!("{}{length:064x}", selector("getL1FeeUpperBound(uint256)")),
        control,
    )
    .await?;
    let operator = oracle(
        rpc,
        format!(
            "{}{:064x}",
            selector("getOperatorFee(uint256)"),
            fees.gas_limit
        ),
        control,
    )
    .await?;
    let result = apply_op_fees(component, fees, native, pin, estimate, upper, operator)?;
    if result["ready"] != true {
        // Both the unknown-block probe and the real call carry the unsigned
        // wire inside their calldata. Keep only the digest on a blocked result.
        for observation in &mut rpc.observations[start..end] {
            let call = observation.params[0]
                .as_object_mut()
                .ok_or_else(|| err("EVM_RPC_DATA"))?;
            let input = call.remove("data").ok_or_else(|| err("EVM_RPC_DATA"))?;
            let bytes = data(&input, None)?;
            call.insert(
                "data_sha256".into(),
                hex::encode(Sha256::digest(bytes)).into(),
            );
        }
    }
    Ok(result)
}

/// Uses wall time both before reading the snapshot and after the last RPC.
/// A ready result is not production authorization or independent verification.
pub async fn prepare(
    config: &Config,
    plan: &SplitPlan,
    pools: &[Pool],
    request: Request,
) -> Result<CapturedPreparation> {
    run(config, plan, pools, request, None).await
}

/// Historical clock overrides are restricted to the offline loopback driver.
pub async fn prepare_replay(
    config: &Config,
    plan: &SplitPlan,
    pools: &[Pool],
    request: Request,
    now_ms: u64,
) -> Result<CapturedPreparation> {
    run(config, plan, pools, request, Some(now_ms)).await
}

async fn run(
    config: &Config,
    plan: &SplitPlan,
    pools: &[Pool],
    request: Request,
    replay: Option<u64>,
) -> Result<CapturedPreparation> {
    let oracle = oracle_pin(config)?;
    let url = reqwest::Url::parse(&config.url).map_err(|_| err("EVM_RPC_CONFIG"))?;
    let local = url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if (!local && (replay.is_some() || url.scheme() != "https"))
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || !config.genesis_hash.strip_prefix("0x").is_some_and(digest)
        || !digest(&config.factory_code_sha256)
        || !digest(&config.executor.code_sha256)
        || !(21_000..=15_000_000).contains(&request.gas_limit)
        || request.max_priority_fee_per_gas > request.max_fee_per_gas
    {
        return Err(err("EVM_RPC_CONFIG"));
    }
    let (context, snapshot) = match plan {
        SplitPlan::ExactIn(p) => (&p.context, &p.snapshot),
        SplitPlan::ExactOut(p) => (&p.context, &p.snapshot),
    };
    let policy = config.allowance_policy(&context.sell_token)?;
    let now = || replay.unwrap_or_else(clock_ms);
    let started = Instant::now();
    let at = now();
    let remaining = context
        .deadline_ms
        .checked_sub(at)
        .filter(|m| *m > 0)
        .ok_or_else(|| err("QUOTE_EXPIRED"))?;
    let limit = Duration::from_millis(15_000.min(remaining));
    let operation = async {
        let bound = bind(plan, pools, &config.executor, at)?;
        let tx = &bound.transaction;
        let pool = pools
            .iter()
            .find(|p| p.pool_id == bound.pool_id)
            .ok_or_else(|| err("MISSING_POOL"))?;
        let pool_code = if pool.protocol == "pancake-v2" {
            pool.v2.as_ref().map(|v| &v.code_sha256)
        } else {
            pool.stable.as_ref().map(|v| &v.code_sha256)
        };
        let pin = config
            .pool_code_sha256
            .get(&pool.pool_id)
            .filter(|s| digest(s))
            .ok_or_else(|| err("EVM_RPC_POOL_NOT_ADMITTED"))?;
        if pool_code != Some(pin) {
            return Err(err("EVM_RPC_POOL_NOT_ADMITTED"));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(limit)
            .build()
            .map_err(|_| err("EVM_RPC_CONFIG"))?;
        let mut rpc = Rpc {
            client,
            url: config.url.clone(),
            max_calls: 64,
            bytes_left: 2 * 1024 * 1024,
            anchor: json!({"blockHash":snapshot.block.hash,"requireCanonical":true}),
            caller: tx.from.clone(),
            observations: Vec::new(),
        };
        let chain = check_chain(&mut rpc, config).await?;
        let header = rpc.header(snapshot).await?;
        let base_fee = quantity(&header["baseFeePerGas"])?;
        let control = controls(&mut rpc, pool, tx).await?;
        rpc.code(&tx.from, "", true).await?;
        rpc.code(&tx.to, &config.executor.code_sha256, false)
            .await?;
        for token in [&pool.token0, &pool.token1] {
            let pin = config
                .token_code_sha256
                .get(token)
                .filter(|s| digest(s) && admitted_runtime(chain, token, s))
                .ok_or_else(|| err("EVM_RPC_TOKEN_NOT_ADMITTED"))?;
            rpc.code(token, pin, false).await?;
            match pin.as_str() {
                BASE_USDC_SHA => {
                    verify_usdc(
                        &mut rpc,
                        &control,
                        token,
                        IMPLEMENTATION,
                        IMPLEMENTATION_SHA,
                    )
                    .await?;
                }
                OP_USDC_SHA => {
                    verify_usdc(
                        &mut rpc,
                        &control,
                        token,
                        OP_IMPLEMENTATION,
                        OP_IMPLEMENTATION_SHA,
                    )
                    .await?;
                }
                _ => {}
            }
        }
        verify_pool(&mut rpc, pool, &config.factory_code_sha256).await?;
        let (funding, fees) = capture_funding(
            &mut rpc, context, snapshot, &tx.to, chain, base_fee, &request,
        )
        .await?;
        policy.validate_funding(chain, &funding.allowance)?;
        let component = evm::prepare_bound(
            context,
            snapshot,
            &bound.plan_hash,
            &bound.binding_hash,
            tx,
            &bound.amount_in,
            &funding,
            &fees,
            now(),
        )?;
        let result = match oracle {
            Some(pin) if component.ready => {
                reserve_op_fees(
                    &mut rpc,
                    &control,
                    component,
                    &fees,
                    &funding.native_balance,
                    pin,
                )
                .await?
            }
            _ => serde_json::to_value(component).map_err(|_| err("HASH_ENCODING"))?,
        };
        let result = commit(result, &policy)?;
        if result["ready"] == true {
            // The executor itself enforces the exact payer and recipient deltas.
            // The successful ABI response contains no return values.
            let response=rpc.call("eth_call",json!([{"from":tx.from,"to":tx.to,
                "value":"0x0","data":tx.data,"gas":format!("0x{:x}",request.gas_limit)},rpc.anchor])).await?;
            if response != "0x" {
                return Err(err("EVM_DIRECT_V2_RETURN"));
            }
        }
        if rpc.header(snapshot).await? != header {
            return Err(err("EVM_RPC_BLOCK_CHANGED"));
        }
        if uint64(
            &rpc.call("eth_getTransactionCount", json!([tx.from, "pending"]))
                .await?,
        )? != fees.nonce
        {
            return Err(err("PREPARATION_EVM_NONCE_CHANGED"));
        }
        check_chain(&mut rpc, config).await?;
        Ok(CapturedPreparation {
            result,
            observations: rpc.observations,
            funding,
            fees,
        })
    };
    let result = tokio::time::timeout(limit, operation)
        .await
        .map_err(|_| err("EVM_RPC_TIMEOUT"))??;
    if now() >= context.deadline_ms {
        return Err(err("QUOTE_EXPIRED"));
    }
    if started.elapsed() >= limit {
        return Err(err("EVM_RPC_TIMEOUT"));
    }
    Ok(result)
}

async fn check_chain(rpc: &mut Rpc, config: &Config) -> Result<u64> {
    let chain = uint64(&rpc.call("eth_chainId", json!([])).await?)?;
    if format!("evm:{chain}") != config.executor.chain_key {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    let genesis = rpc
        .call("eth_getBlockByNumber", json!(["0x0", false]))
        .await?;
    if genesis["hash"] != config.genesis_hash || uint64(&genesis["number"])? != 0 {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    Ok(chain)
}

async fn controls(rpc: &mut Rpc, pool: &Pool, tx: &Transaction) -> Result<Value> {
    let mut random = [0u8; 32];
    SystemRandom::new()
        .fill(&mut random)
        .map_err(|_| err("EVM_RPC_CONTROL_ENTROPY"))?;
    let control = json!({"blockHash":format!("0x{}",hex::encode(random)),"requireCanonical":true});
    for (method, params) in [
        ("eth_getBalance", json!([tx.from, control])),
        ("eth_getTransactionCount", json!([tx.from, control])),
        ("eth_getCode", json!([tx.to, control])),
        (
            "eth_call",
            json!([{"from":tx.from,"to":pool.pool_id,"data":"0x0902f1ac"},control]),
        ),
    ] {
        rpc.require_unknown_block(method, params).await?;
    }
    if pool.protocol == "pancake-v2" {
        rpc.require_unknown_block("eth_getStorageAt", json!([pool.pool_id, "0xc", control]))
            .await?;
    }
    Ok(control)
}

async fn verify_pool(rpc: &mut Rpc, pool: &Pool, factory_pin: &str) -> Result<()> {
    let pair = &pool.pool_id;
    let (factory, code, expected) = if pool.protocol == "pancake-v2" {
        let v = pool
            .v2
            .as_ref()
            .ok_or_else(|| err("V2_IDENTITY_REQUIRED"))?;
        (
            &v.factory,
            &v.code_sha256,
            v2_swap::PANCAKE_FACTORY_CODE_SHA256,
        )
    } else {
        let v = pool
            .stable
            .as_ref()
            .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
        rpc.code(&v.implementation, &v.implementation_code_sha256, false)
            .await?;
        (&v.factory, &v.code_sha256, v.factory_code_sha256.as_str())
    };
    if expected != factory_pin {
        return Err(err("EVM_RPC_CONFIG"));
    }
    rpc.code(factory, expected, false).await?;
    rpc.code(pair, code, false).await?;
    for (method, expected) in [
        ("0xc45a0155", factory),
        ("0x0dfe1681", &pool.token0),
        ("0xd21220a7", &pool.token1),
    ] {
        address_result(&rpc.contract(pair, method).await?, expected)?;
    }
    if pool.protocol == "pancake-v2" {
        let swap = pool
            .v2
            .as_ref()
            .and_then(|v| v.swap.as_ref())
            .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
        return rpc.verify_pair_balances(pool, swap).await;
    }
    let fee_call = format!(
        "{}{}{}",
        selector("getFee(address,bool)"),
        word_address(pair)?,
        "0".repeat(64)
    );
    if data(&rpc.contract(pair, &selector("stable()")).await?, Some(32))? != [0; 32]
        || pool.fee_denominator != 10000
        || Amount::from_be_bytes(&data(&rpc.contract(factory, &fee_call).await?, Some(32))?)?
            != Amount::checked(pool.fee_numerator.into())?
    {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    let reserves = data(&rpc.contract(pair, "0x0902f1ac").await?, Some(96))?;
    let balance = format!("0x70a08231{}", word_address(pair)?);
    for (i, token, amount) in [
        (0, &pool.token0, &pool.reserve0),
        (32, &pool.token1, &pool.reserve1),
    ] {
        if Amount::from_be_bytes(&reserves[i..i + 32])? != *amount
            || Amount::from_be_bytes(&data(&rpc.contract(token, &balance).await?, Some(32))?)?
                != *amount
        {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    Ok(())
}

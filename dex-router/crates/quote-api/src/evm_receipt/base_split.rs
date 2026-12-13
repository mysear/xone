//! RPC observation of an externally broadcast Base split. Only the
//! local receipt journal can be written, and only when explicitly requested.
use super::{
    base_settlement, committed_receipt, err, hash, json, quantity_u64, receipt_bytes, receipt_hex,
    rpc, transactions, verify_execution_header, Api, Result, Value,
};
use crate::{
    failure, local_simulation::Failure, read_execution_request, simulation_failure, Bucket,
    HttpError,
};
use axum::{
    extract::{Request, State},
    http::HeaderMap,
    Json,
};
use serde::{de, Deserialize};
use sha2::{Digest, Sha256};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

const BASE: &str = "evm:8453";
const INVALID: &str = "INVALID_RECEIPT_REQUEST";
const MISMATCH: &str = "EVM_NODE_RECEIPT_MISMATCH";
const DISAGREE: &str = "EVM_NODE_RECEIPT_WITNESS_MISMATCH";

mod finality;
mod proof;

#[derive(Clone, Copy)]
struct NodeChecks {
    balances: bool,
    pools: bool,
    state_proof: bool,
    token_proof: bool,
    pending: bool,
}

enum Witness<'a> {
    Off,
    Compare,
    Finality(Option<&'a Value>),
}

impl<'a> Witness<'a> {
    fn new(compare: bool, require_finality: bool, pinned: Option<&'a Value>) -> Self {
        if require_finality || pinned.is_some() {
            Self::Finality(pinned)
        } else if compare {
            Self::Compare
        } else {
            Self::Off
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReceiptRequest {
    transaction_hash: String,
    #[serde(default, deserialize_with = "binding_value")]
    binding: Value,
    #[serde(default, deserialize_with = "binding_digest")]
    binding_hash: Option<String>,
    #[serde(default)]
    check_balances: bool,
    #[serde(default)]
    check_pool_balances: bool,
    #[serde(default)]
    check_state_proof: bool,
    #[serde(default)]
    check_token_proof: bool,
    #[serde(default)]
    check_witness: bool,
    #[serde(default)]
    check_finality: bool,
    #[serde(default)]
    check_pending: bool,
    #[serde(default)]
    persist: bool,
}

pub(super) fn binding_digest<'de, D: de::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

// build.binding contains only objects, strings and booleans. Reject duplicate
// keys before converting to Value, including in the nested transaction.
pub(super) fn binding_value<'de, D: de::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Value, D::Error> {
    struct Binding;
    impl<'de> de::DeserializeSeed<'de> for Binding {
        type Value = Value;
        fn deserialize<T: de::Deserializer<'de>>(
            self,
            d: T,
        ) -> std::result::Result<Value, T::Error> {
            d.deserialize_any(self)
        }
    }
    impl<'de> de::Visitor<'de> for Binding {
        type Value = Value;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an execution binding")
        }
        fn visit_str<E: de::Error>(self, s: &str) -> std::result::Result<Value, E> {
            Ok(s.into())
        }
        fn visit_bool<E: de::Error>(self, b: bool) -> std::result::Result<Value, E> {
            Ok(b.into())
        }
        fn visit_map<M: de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Value, M::Error> {
            let mut obj = serde_json::Map::new();
            while let Some(key) = map.next_key::<String>()? {
                if obj.insert(key, map.next_value_seed(Binding)?).is_some() {
                    return Err(de::Error::custom("duplicate binding field"));
                }
            }
            Ok(Value::Object(obj))
        }
    }
    d.deserialize_map(Binding)
}

pub(crate) async fn receipt(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    if !api.admit(&headers, Bucket::Simulation)?.is_admin() {
        return Err(failure(err("TENANT_POLICY_DENIED")));
    }
    let request: ReceiptRequest = read_execution_request(&api, request, deadline, INVALID).await?;
    let Some(raw) = request.transaction_hash.strip_prefix("0x") else {
        return Err(failure(err(INVALID)));
    };
    if !digest(raw)
        || match &request.binding_hash {
            Some(id) => !request.persist || !request.binding.is_null() || !digest(id),
            None => request.binding.is_null(),
        }
    {
        return Err(failure(err(INVALID)));
    }
    let _permit = api
        .permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| failure(err("RATE_LIMITED")))?;
    tokio::time::timeout_at(deadline.into(), observe(&api, request, deadline))
        .await
        .map_err(|_| simulation_failure(Failure::new("SIMULATION_TIMEOUT", "base_receipt")))?
        .map(Json)
        .map_err(|error| {
            if error.0 == "SIMULATION_TIMEOUT" {
                simulation_failure(Failure::new("SIMULATION_TIMEOUT", "base_receipt"))
            } else {
                failure(error)
            }
        })
}

pub(super) fn digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub(super) async fn refresh(
    api: &Api,
    row: &crate::execution_receipts::SignedBuildSummary,
    deadline: Instant,
    checks: &super::tracked::BaseChecks,
) -> Result<Value> {
    let request = ReceiptRequest {
        transaction_hash: row.transaction_hash.clone(),
        binding_hash: Some(row.binding_hash.clone()),
        persist: true,
        check_pending: true,
        check_balances: checks.check_balances,
        check_pool_balances: checks.check_pool_balances,
        check_state_proof: checks.check_state_proof,
        check_token_proof: checks.check_token_proof,
        check_witness: checks.check_witness,
        check_finality: checks.check_finality,
        ..Default::default()
    };
    observe(api, request, deadline).await
}

async fn observe(api: &Api, request: ReceiptRequest, deadline: Instant) -> Result<Value> {
    let ReceiptRequest {
        transaction_hash,
        mut binding,
        binding_hash,
        check_balances,
        check_pool_balances,
        check_state_proof,
        check_token_proof,
        mut check_witness,
        check_finality,
        check_pending,
        persist,
    } = request;
    check_witness |= check_finality;
    let check_state_proof = check_state_proof || check_token_proof;
    let mut checks = NodeChecks {
        balances: check_balances || check_pool_balances || check_witness || check_state_proof,
        pools: check_pool_balances || check_token_proof,
        state_proof: check_state_proof,
        token_proof: check_token_proof,
        pending: check_pending,
    };
    let registered = super::signed_binding(
        api,
        BASE,
        &transaction_hash,
        binding_hash.as_deref(),
        &binding,
    )?;
    if !persist {
        let mut result = query(
            api,
            &transaction_hash,
            &mut binding,
            checks,
            Witness::new(check_witness, check_finality, None),
        )
        .await?;
        super::annotate_build(
            &mut result,
            super::signed_binding(api, BASE, &transaction_hash, None, &binding)?,
        )?;
        return Ok(result);
    }
    let journal = api
        .receipts
        .as_ref()
        .ok_or_else(|| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
    let id = binding_hash
        .as_deref()
        .or_else(|| binding["binding_hash"].as_str())
        .filter(|value| digest(value))
        .ok_or_else(|| err("BASE_V3_SPLIT_BINDING_MISMATCH"))?;
    let genesis = &base_chain(api)?.genesis_hash;
    let previous = journal
        .lock()
        .map_err(|_| err("RECEIPT_LOCK"))?
        .base_load(&transaction_hash, id)?;
    let recovered = binding_hash.is_some();
    let pinned = previous
        .as_ref()
        .and_then(|record| record.observation.get("finality"))
        .cloned();
    let revision = if let Some(record) = previous {
        if record.observation["genesisHash"] != *genesis {
            return Err(err("EVM_RPC_WRONG_GENESIS"));
        }
        check_witness |= record.observation.get("witness").is_some();
        if recovered {
            binding = record.binding;
        }
        checks.balances |= record.check_balances;
        checks.pools |= record.check_pool_balances;
        checks.state_proof |= record.observation.get("stateProof").is_some();
        checks.token_proof |= record.observation.get("tokenProof").is_some();
        checks.pending |= record.check_pending;
        record.revision
    } else if let Some(build) = registered {
        binding = build.binding;
        0
    } else if recovered {
        return Err(err("RECEIPT_NOT_FOUND"));
    } else {
        0
    };
    // Never answer from disk. A previously observed transaction can disappear
    // or be included in a different block, even after a successful execution.
    let mut result = query(
        api,
        &transaction_hash,
        &mut binding,
        checks,
        Witness::new(check_witness, check_finality, pinned.as_ref()),
    )
    .await?;
    result["genesisHash"] = json!(genesis);
    // Only strict finality pins the common checkpoint across restarts.
    let checkpoint = result
        .as_object_mut()
        .ok_or_else(|| err(MISMATCH))?
        .remove("witnessCheckpoint");
    let mut journal = journal.lock().map_err(|_| err("RECEIPT_LOCK"))?;
    if Instant::now() >= deadline {
        return Err(err("SIMULATION_TIMEOUT"));
    }
    let saved = journal.base_record_with_pool_checks(
        &binding,
        &result,
        checks.balances,
        checks.pools,
        revision,
    )?;
    super::annotate_build(&mut result, journal.signed_build(BASE, &transaction_hash)?)?;
    if let Some(point) = checkpoint {
        result["witnessCheckpoint"] = point;
    }
    result["journal"] = json!({"revision":saved.revision, "reorganizations":saved.reorganizations,
        "checkBalances":saved.check_balances, "checkWitness":check_witness,
        "checkPending":saved.check_pending, "recovered":recovered});
    if saved.check_pool_balances {
        result["journal"]["checkPoolBalances"] = json!(true);
    }
    if saved.observation.get("finality").is_some() {
        result["journal"]["checkFinality"] = json!(true);
    }
    if saved.observation.get("stateProof").is_some() {
        result["journal"]["checkStateProof"] = json!(true);
    }
    if saved.observation.get("tokenProof").is_some() {
        result["journal"]["checkTokenProof"] = json!(true);
    }
    Ok(result)
}

fn base_chain(api: &Api) -> Result<&xone_config::Chain> {
    api.config
        .config
        .chains
        .iter()
        .find(|c| c.key == BASE && c.rpc_urls.len() == 1)
        .ok_or_else(|| err("PREPARATION_RPC_NOT_CONFIGURED"))
}

async fn query(
    api: &Api,
    transaction_hash: &str,
    binding: &mut Value,
    checks: NodeChecks,
    mode: Witness<'_>,
) -> Result<Value> {
    let config = &api.config.config;
    let executor = config
        .api
        .base_v3_split_execution
        .get(BASE)
        .filter(|e| {
            config
                .simulation
                .evm_allowed_targets(BASE)
                .contains(&e.target)
        })
        .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
    executor.validate()?;
    let chain = base_chain(api)?;
    let binding_hash = std::mem::replace(&mut binding["binding_hash"], "".into());
    if binding_hash != hash(&("base-v3-split/1", &*binding))?
        || binding["executor"]
            != json!({"target":executor.target,"code_sha256":executor.code_sha256})
        || binding["transaction"]["chain_key"] != BASE
        || binding["transaction"]["to"] != executor.target
    {
        return Err(err("BASE_V3_SPLIT_BINDING_MISMATCH"));
    }
    binding["binding_hash"] = binding_hash;
    base_settlement::validate_binding(binding)
        .map_err(|_| err("BASE_V3_SPLIT_BINDING_MISMATCH"))?;
    if matches!(mode, Witness::Off) {
        let (result, _) = query_node(api, transaction_hash, binding, executor, checks).await?;
        return Ok(result);
    }
    let url = &config.api.base_receipt_witness_rpc;
    xone_config::validate_base_receipt_witness(&chain.rpc_urls[0], url)?;
    // Give all existing receipt, trie, code and balance reads a request-local
    // source. The shared API keeps its original endpoint, even on cancellation.
    let mut witness = api.clone();
    let alternate = Arc::make_mut(&mut witness.config)
        .config
        .chains
        .iter_mut()
        .find(|c| c.key == BASE)
        .ok_or_else(|| err("BASE_RECEIPT_WITNESS_CONFIG"))?;
    alternate.rpc_urls = vec![url.clone()];

    let mut budgets = [finality::Budget::new(matches!(mode, Witness::Finality(_))); 2];
    let [left, right] = &mut budgets;
    let (primary, secondary) = tokio::try_join!(
        left.checkpoint(api, "finalized"),
        right.checkpoint(&witness, "finalized"),
    )?;
    primary.check_link(&secondary)?;
    let common = if primary.height <= secondary.height {
        &primary
    } else {
        &secondary
    };
    if matches!(mode, Witness::Compare) && primary.height != secondary.height {
        let confirmed = if primary.height < secondary.height {
            right.canonical(&witness, common.height).await?
        } else {
            left.canonical(api, common.height).await?
        };
        if confirmed != *common {
            return Err(err(DISAGREE));
        }
    }
    let (observation, corroborating) = tokio::try_join!(
        query_node(api, transaction_hash, binding, executor, checks),
        query_node(&witness, transaction_hash, binding, executor, checks),
    )?;
    if observation != corroborating {
        return Err(err(DISAGREE));
    }
    let (mut result, inclusion) = observation;
    // Both queries re-read the canonical target after balance checks. This
    // corroborates node reports, not ancestry proofs or L1 finality.
    let covered = if let Some(target) = inclusion.as_ref() {
        target.check_link(&primary)?;
        target.check_link(&secondary)?;
        common.height >= target.height
    } else {
        false
    };
    result["witness"] = json!({"sources":2, "matched":true, "finalizedTagCoversReceipt":covered});
    result["witnessCheckpoint"] =
        json!({"blockNumber":format!("0x{:x}",common.height), "blockHash":common.hash});
    if let Witness::Finality(pinned) = mode {
        let target = inclusion.ok_or_else(|| err(DISAGREE))?;
        finality::verify(
            [api, &witness],
            [&primary, &secondary],
            budgets,
            target,
            pinned,
        )
        .await?;
        result["finality"] = result["witnessCheckpoint"].clone();
        result["finality"]["finalizedTagCoversReceipt"] = json!(true);
    }
    Ok(result)
}

#[derive(Clone, PartialEq)]
struct Checkpoint {
    height: u64,
    hash: String,
    parent: String,
    timestamp: u64,
}

impl Checkpoint {
    fn from_verified_header(block: &Value) -> Result<Self> {
        let height = quantity_u64(&block["number"]).map_err(|_| err(DISAGREE))?;
        if height == 0 {
            return Err(err(DISAGREE));
        }
        Ok(Self {
            height,
            timestamp: quantity_u64(&block["timestamp"]).map_err(|_| err(DISAGREE))?,
            hash: block["hash"]
                .as_str()
                .ok_or_else(|| err(DISAGREE))?
                .to_owned(),
            parent: block["parentHash"]
                .as_str()
                .ok_or_else(|| err(DISAGREE))?
                .to_ascii_lowercase(),
        })
    }

    // Hash agreement at a common height cannot override a contradictory
    // parent link in any adjacent pair of observed headers.
    fn check_link(&self, other: &Self) -> Result<()> {
        let (lower, higher) = if self.height <= other.height {
            (self, other)
        } else {
            (other, self)
        };
        match higher.height - lower.height {
            0 if higher != lower => Err(err(DISAGREE)),
            1 if higher.parent != lower.hash => Err(err(DISAGREE)),
            _ => Ok(()),
        }
    }
}

async fn query_node(
    api: &Api,
    transaction_hash: &str,
    binding: &Value,
    executor: &xone_config::BaseV3SplitExecutor,
    checks: NodeChecks,
) -> Result<(Value, Option<Checkpoint>)> {
    let chain = base_chain(api)?;
    if quantity_u64(&rpc(api, BASE, "eth_chainId", json!([])).await?)? != 8453 {
        return Err(err("EVM_RPC_WRONG_CHAIN"));
    }
    let genesis = rpc(api, BASE, "eth_getBlockByNumber", json!(["0x0", false])).await?;
    if genesis["number"] != "0x0"
        || genesis["hash"] != chain.genesis_hash
        || !chain.genesis_hash.strip_prefix("0x").is_some_and(digest)
    {
        return Err(err("EVM_RPC_WRONG_GENESIS"));
    }
    let receipt = rpc(
        api,
        BASE,
        "eth_getTransactionReceipt",
        json!([transaction_hash]),
    )
    .await?;
    let mut result = json!({
        "chainKey":BASE, "transactionHash":transaction_hash, "bindingHash":binding["binding_hash"],
        "authority":"NODE_OBSERVATION", "bindingSource":"CALLER_SUPPLIED", "quoteVerified":false,
        "finalized":false, "submitted":false, "broadcast":false, "verified":false,
        "blockHash":receipt["blockHash"], "blockNumber":receipt["blockNumber"],
        "transactionIndex":receipt["transactionIndex"], "status":"NOT_OBSERVED", "settlement":null,
    });
    if checks.pending {
        result["pending"] = Value::Null;
    }
    if receipt.is_null() {
        if checks.state_proof {
            return Err(err(MISMATCH));
        }
        if checks.pending {
            result["pending"] = transactions::pending(api, BASE, transaction_hash, binding).await?;
            if !result["pending"].is_null() {
                result["status"] = json!("PENDING");
            }
        }
        return Ok((result, None));
    }
    if receipt["transactionHash"] != transaction_hash
        || receipt["type"] != "0x2"
        || receipt["from"] != binding["transaction"]["from"]
        || receipt["to"] != executor.target
        || receipt.get("contractAddress") != Some(&Value::Null)
        || quantity_u64(&receipt["blockNumber"])? == 0
    {
        return Err(err(MISMATCH));
    }
    let at = json!([receipt["blockNumber"], false]);
    let block = rpc(api, BASE, "eth_getBlockByNumber", at.clone()).await?;
    if block["hash"] != receipt["blockHash"] || block["number"] != receipt["blockNumber"] {
        return Err(err("SNAPSHOT_REORGED"));
    }
    let hashes = verify_header(&block)?;
    if hashes.len() > transactions::MAX_TRANSACTIONS {
        return Err(err("EVM_NODE_RECEIPT_BODY_LIMIT"));
    }
    let receipts = rpc(api, BASE, "eth_getBlockReceipts", json!([block["hash"]])).await?;
    let (index, committed) =
        committed_receipt(&block, hashes, &receipts, transaction_hash, "base-jovian")?;
    if committed != &receipt
        || index == 0
        // The header commits the state after the last transaction only.
        || (checks.state_proof && hashes.len().checked_sub(1) != Some(index))
        || receipts[0]["status"] != "0x1"
        || receipts[0]["type"] != "0x7e"
    {
        return Err(err(MISMATCH));
    }
    let wires = transactions::verified_wires(api, BASE, &block, hashes).await?;
    let parameters = base_settlement::verify_da(&block, &receipts, &wires)?;
    let code = rpc(
        api,
        BASE,
        "eth_getCode",
        json!([executor.target,
        {"blockHash":block["hash"],"requireCanonical":true}]),
    )
    .await?;
    let bytes = hex::decode(receipt_hex(&code)?).map_err(|_| err(MISMATCH))?;
    if bytes.is_empty() || hex::encode(Sha256::digest(&bytes)) != executor.code_sha256 {
        return Err(err(MISMATCH));
    }
    let mut settlement =
        base_settlement::reconcile(&block, committed, &parameters, &wires[index], binding)?;
    if checks.balances {
        settlement
            .check_balances(api, &block, index, hashes.len(), checks.pools)
            .await?;
    }
    if checks.state_proof {
        result["stateProof"] = proof::check(
            api,
            &block,
            committed,
            &bytes,
            &settlement.value["balances"],
        )
        .await?;
    }
    if checks.token_proof {
        result["tokenProof"] = settlement.token_proof(api, &block).await?;
    }
    let latest = rpc(api, BASE, "eth_getBlockByNumber", at).await?;
    if latest["hash"] != block["hash"]
        || latest["number"] != block["number"]
        || verify_header(&latest)? != hashes
    {
        return Err(err("SNAPSHOT_REORGED"));
    }
    result["status"] = settlement.value["status"].clone();
    result["settlement"] = settlement.value;
    Ok((result, Some(Checkpoint::from_verified_header(&block)?)))
}

fn verify_header(block: &Value) -> Result<&[Value]> {
    // Jovian uses the Prague layout. Its withdrawalsRoot is the message
    // passer storage root, not the trie of the empty withdrawals list.
    verify_execution_header(block, "prague")?;
    let extra = receipt_bytes::<17>(&block["extraData"])?;
    if extra[0] != 1
        || extra[1..5] == [0; 4]
        || extra[5..9] == [0; 4]
        || block["withdrawals"] != json!([])
        || block["requestsHash"]
            != "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        || quantity_u64(&block["gasUsed"])? > quantity_u64(&block["gasLimit"])?
    {
        return Err(err(MISMATCH));
    }
    block["transactions"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| err(MISMATCH))
}

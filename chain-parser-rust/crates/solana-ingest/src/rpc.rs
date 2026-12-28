use crate::source_wal::{BaselineRead, Recorder, SourceWal, WalLimits};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::path::Path;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;
use tokio::time::Instant;
use xone_config::Chain;
use xone_domain::{err, hash, scope_hash, Amount, BlockRef, Result, Snapshot, SnapshotRef};
#[path = "baseline_selection.rs"]
pub(crate) mod baseline_selection;
pub const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
pub const CPMM_PROGRAM: &str = "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C";
pub(crate) const MAX_ACCOUNT_SHARDS: usize = 32;
const EXECUTION_MEMO_PROGRAM: &str = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";

pub(crate) fn center_tick_window(
    index: i32,
    span: i32,
    count: usize,
    range: RangeInclusive<i32>,
) -> Option<Vec<i32>> {
    let (lower, upper) = range.into_inner();
    let count = count as i32;
    if !(lower..=upper).contains(&index) || upper - lower + 1 < count {
        return None;
    }
    let first = (index - count / 2).clamp(lower, upper - count + 1);
    Some((first..first + count).map(|i| i * span).collect())
}
#[derive(Clone)]
pub struct Rpc {
    pub http: reqwest::Client,
    pub max_bytes: usize,
}

pub(crate) struct HeadPath {
    url: String,
    genesis: String,
    blocks: BTreeMap<u64, (BlockRef, u64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinalizedBankWitness {
    pub source_sha256: String,
    pub slot: u64,
    pub blockhash: String,
    pub parent_slot: u64,
    pub previous_blockhash: String,
}

impl FinalizedBankWitness {
    pub(crate) fn matches_bank(
        &self,
        slot: u64,
        blockhash: &str,
        parent_slot: u64,
        previous_blockhash: &str,
    ) -> bool {
        self.slot == slot
            && self.blockhash == blockhash
            && self.parent_slot == parent_slot
            && self.previous_blockhash == previous_blockhash
            && parent_slot < slot
            && self.source_sha256.len() == 64
            && self.source_sha256.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    }

    pub(crate) fn admitted_by(&self, urls: &[String], block: &BlockRef) -> bool {
        self.matches_bank(
            block.number_or_slot,
            &block.hash,
            self.parent_slot,
            &block.parent_hash,
        ) && urls.iter().any(|url| source_fingerprint(url) == self.source_sha256)
    }
}

pub(crate) fn source_fingerprint(url: &str) -> String {
    hex::encode(Sha256::digest(url.as_bytes()))
}

pub(crate) fn build_client(timeout: Duration) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|_| err("RPC_CLIENT_CONFIG"))
}

pub(crate) fn provider_deadline(deadline: Instant, remaining_providers: usize) -> Instant {
    if remaining_providers == 1 {
        return deadline;
    }
    // Reserve time for fallback and pass unused time to subsequent providers.
    let now = Instant::now();
    let remaining = u32::try_from(remaining_providers).unwrap_or(u32::MAX);
    now + deadline.saturating_duration_since(now) / remaining
}

impl Rpc {
    pub(crate) async fn finalized_bank_witness(
        &self,
        urls: &[String],
        genesis_hash: &str,
        bank: &crate::stream::CommittedBank,
        deadline: Instant,
    ) -> Result<FinalizedBankWitness> {
        const RETRY_INTERVAL: Duration = Duration::from_millis(100);
        let mut unavailable = err("STREAM_FINALIZED_WITNESS_UNAVAILABLE");
        loop {
            for (index, url) in urls.iter().enumerate() {
                let attempt_deadline = provider_deadline(deadline, urls.len() - index);
                match tokio::time::timeout_at(
                    attempt_deadline,
                    self.finalized_bank_witness_at(url, genesis_hash, bank),
                )
                .await
                {
                    Ok(Ok(witness)) => return Ok(witness),
                    Ok(Err(error)) if error.0 == "STREAM_FINALIZED_WITNESS_CONFLICT" => {
                        return Err(error);
                    }
                    Ok(Err(error)) if error.0 == "STREAM_FINALIZED_WITNESS_GENESIS" => {
                        unavailable = error;
                    }
                    _ => {}
                }
            }
            let retry_at = Instant::now() + RETRY_INTERVAL;
            if retry_at >= deadline {
                return Err(unavailable);
            }
            // The native finalized notification can arrive just before another
            // node makes that slot available through its public RPC.
            tokio::time::sleep_until(retry_at).await;
        }
    }

    async fn finalized_bank_witness_at(
        &self,
        url: &str,
        expected_genesis: &str,
        bank: &crate::stream::CommittedBank,
    ) -> Result<FinalizedBankWitness> {
        let remaining = AtomicUsize::new(self.max_bytes.min(16 * 1024));
        let remaining = &remaining;
        let read = |method, params| async move {
            let body = self
                .response_with_budget(url, method, params, remaining, "RPC_RESPONSE_LIMIT")
                .await?;
            decode_reply(&body)
        };
        let slot = bank.bank.slot;
        let genesis_params = json!([]);
        let slot_params = json!([{"commitment":"finalized"}]);
        let header_params = crate::history_runtime::finalized_header_params(slot);
        let (genesis, finalized, block) = tokio::try_join!(
            read("getGenesisHash", &genesis_params),
            read("getSlot", &slot_params),
            read("getBlock", &header_params),
        )?;
        if genesis.as_str() != Some(expected_genesis) {
            return Err(err("STREAM_FINALIZED_WITNESS_GENESIS"));
        }
        if finalized.as_u64().is_none_or(|root| root < slot) {
            return Err(err("STREAM_FINALIZED_WITNESS_UNAVAILABLE"));
        }
        let (blockhash, parent_slot, previous_blockhash) =
            crate::history_runtime::header(slot, &block, xone_observability::now_ms())?;
        let witness = FinalizedBankWitness {
            source_sha256: source_fingerprint(url),
            slot,
            blockhash,
            parent_slot,
            previous_blockhash,
        };
        if !witness.matches_bank(
            slot,
            &bank.blockhash,
            bank.parent.bank.slot,
            &bank.parent.blockhash,
        ) {
            return Err(err("STREAM_FINALIZED_WITNESS_CONFLICT"));
        }
        Ok(witness)
    }

    pub async fn call(&self, url: &str, method: &str, params: Value) -> Result<Value> {
        let body = self
            .response(url, method, &params, self.max_bytes, "RPC_RESPONSE_LIMIT")
            .await?;
        decode_reply(&body)
    }
    async fn response(
        &self,
        url: &str,
        method: &str,
        params: &Value,
        limit: usize,
        limit_error: &'static str,
    ) -> Result<Vec<u8>> {
        self.response_with_budget(url, method, params, &AtomicUsize::new(limit), limit_error)
            .await
    }
    async fn response_with_budget(
        &self,
        url: &str,
        method: &str,
        params: &Value,
        remaining: &AtomicUsize,
        limit_error: &'static str,
    ) -> Result<Vec<u8>> {
        let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        self.post_with_budget(url, &request, remaining, limit_error).await
    }

    async fn post_with_budget(
        &self,
        url: &str,
        request: &Value,
        remaining: &AtomicUsize,
        limit_error: &'static str,
    ) -> Result<Vec<u8>> {
        if remaining.load(Ordering::Relaxed) == 0 {
            return Err(err(limit_error));
        }
        let mut response = self
            .http
            .post(url)
            .json(request)
            .send()
            .await
            .map_err(|_| err("RPC_NETWORK"))?;
        if request.is_array() && matches!(response.status().as_u16(), 400 | 413 | 415 | 422) {
            return Err(err("RPC_BATCH_REJECTED"));
        }
        if !response.status().is_success() {
            return Err(err("RPC_HTTP_STATUS"));
        }
        let mut b = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| err("RPC_NETWORK"))? {
            if remaining
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |size| {
                    size.checked_sub(chunk.len())
                })
                .is_err()
            {
                return Err(err(limit_error));
            }
            b.extend(chunk);
        }
        Ok(b)
    }
    pub async fn current_baseline(&self, ch: &Chain) -> Result<Snapshot> {
        self.current_baseline_recorded(ch, None).await
    }

    pub(crate) async fn quote_head(
        &self,
        chain: &Chain,
        bank: &BlockRef,
        max_age_ms: u64,
        deadline: Instant,
    ) -> Result<BlockRef> {
        self.quote_head_path(chain, bank, max_age_ms, deadline, None).await.map(|(head, _)| head)
    }

    pub(crate) async fn quote_head_path(
        &self,
        chain: &Chain,
        bank: &BlockRef,
        max_age_ms: u64,
        deadline: Instant,
        prior: Option<&HeadPath>,
    ) -> Result<(BlockRef, HeadPath)> {
        for (index, url) in chain.rpc_urls.iter().enumerate() {
            let attempt = provider_deadline(deadline, chain.rpc_urls.len() - index);
            let path = prior.filter(|path| path.url == *url && path.genesis == chain.genesis_hash
                && path.blocks.get(&bank.number_or_slot).is_some_and(|(block, _)| block == bank));
            if let Ok(Ok(head)) =
                tokio::time::timeout_at(attempt, self.quote_head_at(url, chain, bank, max_age_ms, path))
                    .await
            {
                return Ok(head);
            }
        }
        Err(err("QUOTE_HEAD_UNAVAILABLE"))
    }

    pub(crate) async fn quote_head_at(
        &self,
        url: &str,
        chain: &Chain,
        bank: &BlockRef,
        max_age_ms: u64,
        prior: Option<&HeadPath>,
    ) -> Result<(BlockRef, HeadPath)> {
        let genesis_request = self.call(url, "getGenesisHash", json!([]));
        let slot_request = self.call(url, "getSlot", json!([{"commitment":"confirmed"}]));
        tokio::pin!(genesis_request);
        tokio::pin!(slot_request);
        let slot = tokio::select! {
            genesis_result = &mut genesis_request => {
                let genesis = genesis_result?;
                if genesis.as_str() != Some(chain.genesis_hash.as_str()) {
                    return Err(err("RPC_GENESIS_MISMATCH"));
                }
                slot_request.await?
            }
            slot_result = &mut slot_request => {
                match slot_result {
                    Ok(slot) => {
                        let genesis = genesis_request.await?;
                        if genesis.as_str() != Some(chain.genesis_hash.as_str()) {
                            return Err(err("RPC_GENESIS_MISMATCH"));
                        }
                        slot
                    }
                    Err(slot_error) => {
                        let genesis = genesis_request.await?;
                        if genesis.as_str() != Some(chain.genesis_hash.as_str()) {
                            return Err(err("RPC_GENESIS_MISMATCH"));
                        }
                        return Err(slot_error);
                    }
                }
            }
        }
            .as_u64()
            .filter(|slot| *slot >= bank.number_or_slot)
            .ok_or_else(|| err("QUOTE_HEAD_BANK_MISMATCH"))?;
        let header = self
            .call(url, "getBlock", block_params(slot, "confirmed"))
            .await?;
        let head = block_reference(&chain.key, slot, &header)?;
        let mut parent = header["parentSlot"].as_u64().ok_or_else(|| err("BLOCK_PARENT_SLOT_INVALID"))?;
        let mut blocks = BTreeMap::new();
        blocks.insert(slot, (head.clone(), parent));
        // Count actual parents, not the numerical slot gap. A skipped slot
        // has no block. The provider deadline covers the whole walk.
        const MAX_PARENT_LINKS: usize = 64;
        let mut seen = BTreeSet::new();
        let mut prefetched = BTreeMap::new();
        let mut attempted_batch = false;
        let mut confirmed = head.clone();
        while confirmed.number_or_slot > bank.number_or_slot {
            if seen.len() >= MAX_PARENT_LINKS
                || !seen.insert(confirmed.hash.clone())
                || parent < bank.number_or_slot
                || confirmed.hash == bank.hash
                || confirmed.hash == bank.parent_hash
                || (parent == bank.number_or_slot) != (confirmed.parent_hash == bank.hash)
            {
                return Err(err("QUOTE_HEAD_BANK_MISMATCH"));
            }
            // Both boundaries remain live reads. An interior link must be
            // named by its child's exact parent slot and hash, and lead to
            // the same Bank within a previously verified path.
            let linked = prior.and_then(|path| path.blocks.get(&parent)).filter(|(block, next)| {
                block.hash == confirmed.parent_hash && *next > bank.number_or_slot
            });
            let cached = linked.filter(|_| {
                confirmed.number_or_slot != slot && !prefetched.contains_key(&parent)
            });
            if let Some((previous, next)) = cached {
                if previous.timestamp_ms > confirmed.timestamp_ms {
                    return Err(err("QUOTE_HEAD_BANK_MISMATCH"));
                }
                blocks.insert(parent, (previous.clone(), *next));
                confirmed = previous.clone();
                parent = *next;
                continue;
            }
            // Bridge a typical confirmed/finalized gap in one round trip.
            // Speculate once per provider. Never infer a parent from a
            // neighbouring slot or from the order of the response array.
            // A short new prefix can reach the last verified tip cheaply.
            // A Bank-only cache, a distant tip, or a fork needs a fresh batch.
            let near_tip = prior.and_then(|path| path.blocks.last_key_value())
                .is_some_and(|(tip, _)| *tip < parent && parent - *tip < 12);
            if !attempted_batch && linked.is_none() && !near_tip && parent - bank.number_or_slot >= 12 {
                attempted_batch = true;
                let first = bank.number_or_slot.max(parent.saturating_sub(MAX_PARENT_LINKS as u64 - 1));
                let batch = Value::Array((first..=parent).map(|id| {
                    json!({"jsonrpc":"2.0","id":id,"method":"getBlock","params":block_params(id, "confirmed")})
                }).collect());
                match self.post_with_budget(url, &batch, &AtomicUsize::new(self.max_bytes), "RPC_RESPONSE_LIMIT").await {
                    Ok(bytes) => prefetched = decode_head_batch(&bytes, first..=parent)?,
                    // Only retry a rejected request format on this provider.
                    // Rate limits and outages must not fan out into many calls.
                    Err(error) if error.0 == "RPC_BATCH_REJECTED" => {}
                    Err(error) => return Err(error),
                }
            }
            let header = match prefetched.remove(&parent) {
                Some(block) => block,
                None => self.call(url, "getBlock", block_params(parent, "confirmed")).await?,
            };
            let previous = block_reference(&chain.key, parent, &header)?;
            if previous.hash != confirmed.parent_hash || previous.timestamp_ms > confirmed.timestamp_ms {
                return Err(err("QUOTE_HEAD_BANK_MISMATCH"));
            }
            parent = header["parentSlot"].as_u64().ok_or_else(|| err("BLOCK_PARENT_SLOT_INVALID"))?;
            blocks.insert(previous.number_or_slot, (previous.clone(), parent));
            confirmed = previous;
        }
        let now = xone_observability::now_ms();
        if confirmed != *bank
            || head.timestamp_ms < bank.timestamp_ms
            || head.timestamp_ms > now.saturating_add(30_000)
            || now.saturating_sub(head.timestamp_ms) > max_age_ms
        {
            return Err(err("QUOTE_HEAD_BANK_MISMATCH"));
        }
        Ok((head, HeadPath { url: url.into(), genesis: chain.genesis_hash.clone(), blocks }))
    }

    pub async fn current_baseline_recorded(
        &self,
        ch: &Chain,
        recorder: Option<&Recorder>,
    ) -> Result<Snapshot> {
        self.select_current_baseline(ch, recorder, None, None, None, &mut None, |_, _| Ok(()))
            .await
    }
    pub(crate) async fn select_current_baseline(
        &self,
        ch: &Chain,
        recorder: Option<&Recorder>,
        previous_finalized: Option<&BlockRef>,
        deadline: Option<Instant>,
        selection: Option<&baseline_selection::Selection>,
        failed_pool: &mut Option<usize>,
        admit: impl Fn(&Snapshot, Option<u64>) -> Result<()>,
    ) -> Result<Snapshot> {
        check_confirmation(ch)?;
        let committed_floor = previous_finalized
            .filter(|block| block.chain_key == ch.key && ch.confirmation_tag == "finalized")
            .map(|block| block.number_or_slot);
        let selection = match selection {
            Some(stats) if stats.matches(ch)? => Some(stats),
            _ => None,
        };
        let plan = selection.map(|stats| stats.plan()).transpose()?;
        let mut last = err("NO_HEALTHY_PROVIDER");
        for index in 0..ch.rpc_urls.len() {
            let (provider, budget) = plan.as_ref().map_or(
                (index, baseline_selection::Budget::Equal),
                |attempts| attempts[index],
            );
            let url = &ch.rpc_urls[provider];
            let started = Instant::now();
            let remaining_providers = ch.rpc_urls.len() - index;
            let attempt_deadline = deadline
                .filter(|_| remaining_providers > 1)
                .map(|end| {
                    budget.deadline(started, end, provider_deadline(end, remaining_providers))
                });
            let mut reader = BaselineReader {
                failed_pool: None,
                max_bytes: self.max_bytes,
                min_shard_slot: committed_floor,
                next_shard_floor: None,
                input: BaselineInput::Network {
                    rpc: self,
                    url,
                    recorder,
                    attempt_deadline,
                    sequences: vec![],
                },
            };
            let read = async {
                let (snapshot, parent_slot) = reader.current_baseline(ch).await?;
                snapshot.validate(&ch.owner_service, ch.assignment_version)?;
                admit(&snapshot, parent_slot)?;
                let slot = snapshot.reference.block.number_or_slot;
                let ancestor = if let Some(previous) =
                    previous_finalized.filter(|previous| slot > previous.number_or_slot)
                {
                    let parent = parent_slot
                        .filter(|parent| *parent < slot)
                        .ok_or_else(|| err("BLOCK_PARENT_SLOT_INVALID"))?;
                    (parent > previous.number_or_slot).then_some(previous)
                } else {
                    None
                };
                if let Some(previous) = ancestor {
                    reader.check_finalized_ancestor(ch, previous).await?;
                }
                Ok::<_, xone_domain::Error>((snapshot, ancestor))
            }
            .await;
            match read {
                Ok((snapshot, ancestor)) => {
                    if let BaselineInput::Network {
                        recorder: Some(recorder),
                        sequences,
                        ..
                    } = reader.input
                    {
                        recorder
                            .finish_baseline(
                                url,
                                sequences,
                                hash(&snapshot)?,
                                ancestor.cloned(),
                                reader.min_shard_slot,
                            )
                            .await?;
                    }
                    // Never credit a cancelled/incomplete WAL read, nor a late
                    // response whose synchronous validation crossed the deadline.
                    if let Some(stats) = selection {
                        let now = Instant::now();
                        if deadline.is_some_and(|end| now < end) {
                            stats.succeeded(provider, now.duration_since(started))?;
                        }
                    }
                    return Ok(snapshot);
                }
                Err(e) if e.0.starts_with("SOURCE_WAL_") => return Err(e),
                Err(e) => {
                    if let Some(stats) = selection {
                        stats.failed(provider)?;
                    }
                    // Only the terminal error can be attributed. A later
                    // provider, timeout or WAL failure supersedes this attempt.
                    if remaining_providers == 1 {
                        *failed_pool = reader.failed_pool;
                    }
                    last = e;
                }
            }
        }
        Err(last)
    }
}

fn block_params(slot: u64, commitment: &str) -> Value {
    json!([slot, {
        "commitment": commitment,
        "transactionDetails": "none",
        "rewards": false,
        "maxSupportedTransactionVersion": 0
    }])
}

fn decode_head_batch(bytes: &[u8], slots: RangeInclusive<u64>) -> Result<BTreeMap<u64, Value>> {
    let invalid = || err("QUOTE_HEAD_BATCH_INVALID");
    let mut reply: Value = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    if reply["jsonrpc"] == "2.0" && reply.get("result").is_none()
        && matches!(reply["error"]["code"].as_i64(), Some(-32600 | -32601))
    {
        return Ok(BTreeMap::new());
    }
    let rows = reply.as_array_mut().ok_or_else(invalid)?;
    if rows.len() != slots.clone().count() {
        return Err(invalid());
    }
    let mut blocks = BTreeMap::new();
    for row in rows {
        let id = row["id"].as_u64().filter(|id| slots.contains(id)).ok_or_else(invalid)?;
        if row["jsonrpc"] != "2.0" || row.get("error").is_some() == row.get("result").is_some() {
            return Err(invalid());
        }
        // Skipped slots can have errors or nulls. If the parent walk
        // actually needs such a slot, block_reference will reject it.
        let result = row.get_mut("result").map(Value::take).unwrap_or(Value::Null);
        if blocks.insert(id, result).is_some() {
            return Err(invalid());
        }
    }
    Ok(blocks)
}

fn block_reference(chain: &str, slot: u64, header: &Value) -> Result<BlockRef> {
    let (hash, parent_hash, timestamp_ms) = validate_bank_anchor(header, slot)?;
    Ok(BlockRef {
        chain_key: chain.into(),
        number_or_slot: slot,
        hash: hash.into(),
        parent_hash: parent_hash.into(),
        timestamp_ms,
    })
}

fn decode_reply(b: &[u8]) -> Result<Value> {
    let mut v: Value = serde_json::from_slice(b).map_err(|_| err("RPC_INVALID_JSON"))?;
    if v["jsonrpc"] != "2.0" || v["id"] != 1 || v.get("error").is_some() || v["result"].is_null() {
        return Err(err("RPC_INVALID_RESULT"));
    }
    Ok(v["result"].take())
}

fn check_confirmation(ch: &Chain) -> Result<()> {
    if ch
        .solana_rpc_account_batch_size
        .is_some_and(|size| ch.confirmation_tag != "finalized" || !(2..=100).contains(&size))
    {
        return Err(err("CONFIG_SOLANA_RPC_ACCOUNT_BATCH_SIZE"));
    }
    if ch.pools.iter().any(|p| {
        matches!(
            p.protocol.as_str(),
            "raydium-clmm-static"
                | "raydium-clmm-token-fee"
                | "raydium-clmm-bitmap"
                | "raydium-clmm-custom-seed"
                | "raydium-clmm-rewards"
                | "raydium-clmm-dynamic"
                | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                | xone_domain::raydium_clmm::ADVANCED_PROFILE
        )
    }) && ch.confirmation_tag != "finalized"
    {
        return Err(err("RAYCLMM_REQUIRES_FINALIZED"));
    }
    if ch
        .pools
        .iter()
        .any(|p| xone_domain::raydium::adapter(&p.protocol).is_some())
        && ch.confirmation_tag != "finalized"
    {
        return Err(err("RAYDIUM_REQUIRES_FINALIZED"));
    }
    if ch.pools.iter().any(|p| {
        matches!(
            p.protocol.as_str(),
            "orca-whirlpools-static"
                | "orca-whirlpools-rewards"
                | "orca-whirlpools-adaptive"
                | "orca-whirlpools-adaptive-rewards"
                | "orca-whirlpools-adaptive-dynamic"
                | xone_domain::orca_token_2022::PROFILE
        )
    }) && ch.confirmation_tag != "finalized"
    {
        return Err(err("ORCA_REQUIRES_FINALIZED"));
    }
    Ok(())
}

enum BaselineInput<'a> {
    Network {
        rpc: &'a Rpc,
        url: &'a str,
        recorder: Option<&'a Recorder>,
        attempt_deadline: Option<Instant>,
        sequences: Vec<u64>,
    },
    Archive {
        wal: &'a SourceWal,
        read: &'a BaselineRead,
        position: usize,
    },
}
struct BaselineReader<'a> {
    failed_pool: Option<usize>,
    max_bytes: usize,
    min_shard_slot: Option<u64>,
    next_shard_floor: Option<u64>,
    input: BaselineInput<'a>,
}

enum BaselineAttempt {
    Complete(Snapshot, Option<u64>),
    Recenter {
        chain: Chain,
        observation: TickWindowObservation,
    },
}

struct TickWindowObservation {
    slot: u64,
    anchor: Option<Value>,
}

/// Reconstruct a completed provider read in an existing WAL, defaulting to the latest. The archive
/// variant consumes only its ordered records and has no network client.
pub async fn replay_baseline(
    path: &Path,
    ch: &Chain,
    limits: WalLimits,
    number: Option<u64>,
) -> Result<(Snapshot, u64, BaselineRead)> {
    check_confirmation(ch)?;
    let wal = SourceWal::open_read_only(path, &ch.key, limits)?;
    let (number, read) = wal.baseline_read(number)?;
    if !ch
        .rpc_urls
        .iter()
        .any(|url| hex::encode(Sha256::digest(url.as_bytes())) == read.source_id)
    {
        return Err(err("SOURCE_WAL_REPLAY_PROVIDER"));
    }
    let mut reader = BaselineReader {
        failed_pool: None,
        max_bytes: limits.max_response_bytes,
        min_shard_slot: read.min_shard_slot,
        next_shard_floor: None,
        input: BaselineInput::Archive {
            wal: &wal,
            read: &read,
            position: 0,
        },
    };
    let (snapshot, parent_slot) = reader.baseline_at(ch).await?;
    if let Some(previous) = &read.finalized_ancestor {
        if parent_slot.is_none_or(|parent| parent <= previous.number_or_slot) {
            return Err(err("SOURCE_WAL_REPLAY_MISMATCH"));
        }
        reader.check_finalized_ancestor(ch, previous).await?;
    }
    if !matches!(reader.input, BaselineInput::Archive { position, .. } if position == read.sequences.len())
        || hash(&snapshot)? != read.snapshot_sha256
    {
        return Err(err("SOURCE_WAL_REPLAY_MISMATCH"));
    }
    snapshot.validate(&ch.owner_service, ch.assignment_version)?;
    Ok((snapshot, number, read))
}

impl BaselineReader<'_> {
    // Resolve a failed batch member only on the error path. Shared accounts
    // (clock, programs, mints, etc.) cannot identify one blocking pool.
    fn dependency<T>(&mut self, ch: &Chain, id: &str, result: Result<T>) -> Result<T> {
        result.inspect_err(|_| {
            if matches!(self.input, BaselineInput::Network { .. }) {
                self.failed_pool = unique_dependency_owner(ch, id);
            }
        })
    }

    async fn current_baseline(&mut self, ch: &Chain) -> Result<(Snapshot, Option<u64>)> {
        let mut result = self.baseline_at(ch).await;
        if ch.solana_rpc_account_batch_size.is_none() {
            return result;
        }
        // A finalized head can advance while the requests are in flight. Read
        // the entire scope again and bind only that attempt to the baseline.
        for _ in 0..2 {
            if !matches!(&result, Err(error) if error.0 == "ACCOUNT_SHARD_CONTEXT_MISMATCH") {
                break;
            }
            let BaselineInput::Network { sequences, .. } = &mut self.input else {
                break;
            };
            sequences.clear();
            self.min_shard_slot = self.next_shard_floor.take().or(self.min_shard_slot);
            result = self.baseline_at(ch).await;
        }
        result
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_capped(method, params, self.max_bytes, "RPC_RESPONSE_LIMIT")
            .await
            .map(|(value, _)| value)
    }
    async fn call_capped(
        &mut self,
        method: &str,
        params: Value,
        limit: usize,
        limit_error: &'static str,
    ) -> Result<(Value, usize)> {
        let body = match &mut self.input {
            BaselineInput::Network {
                rpc,
                url,
                attempt_deadline,
                ..
            } => {
                let response = rpc.response(url, method, &params, limit, limit_error);
                let body = match attempt_deadline {
                    Some(deadline) => tokio::time::timeout_at(*deadline, response)
                        .await
                        .map_err(|_| err("RPC_PROVIDER_DEADLINE"))??,
                    None => response.await?,
                };
                return self.record_response(method, &params, body).await;
            }
            BaselineInput::Archive {
                wal,
                read,
                position,
            } => {
                let seq = read
                    .sequences
                    .get(*position)
                    .ok_or_else(|| err("SOURCE_WAL_REPLAY_INCOMPLETE"))?;
                let record = wal.read(*seq)?;
                if record.session_id != read.session_id
                    || record.source_id != read.source_id
                    || record.method != method
                    || record.params != params
                {
                    return Err(err("SOURCE_WAL_REPLAY_REQUEST_MISMATCH"));
                }
                if record.response.len() > limit || limit == 0 {
                    return Err(err(limit_error));
                }
                *position += 1;
                record.response
            }
        };
        Ok((decode_reply(&body)?, body.len()))
    }
    async fn record_response(
        &mut self,
        method: &str,
        params: &Value,
        body: Vec<u8>,
    ) -> Result<(Value, usize)> {
        if let BaselineInput::Network {
            url,
            recorder: Some(recorder),
            sequences,
            ..
        } = &mut self.input
        {
            sequences.push(recorder.capture_async(url, method, params, &body).await?);
        }
        Ok((decode_reply(&body)?, body.len()))
    }

    async fn prefetch_account_shards(
        &self,
        requests: &[Value],
    ) -> Result<BTreeMap<usize, Result<Vec<u8>>>> {
        let BaselineInput::Network {
            rpc,
            url,
            attempt_deadline,
            ..
        } = &self.input
        else {
            return Ok(BTreeMap::new());
        };
        let remaining = Arc::new(AtomicUsize::new(self.max_bytes));
        let mut replies = BTreeMap::new();
        let mut next = 0;
        for (wave, batch) in requests.chunks(8).enumerate() {
            let mut tasks = tokio::task::JoinSet::new();
            for (offset, params) in batch.iter().cloned().enumerate() {
                let (rpc, url, deadline) = ((*rpc).clone(), (*url).to_owned(), *attempt_deadline);
                let remaining = remaining.clone();
                tasks.spawn(async move {
                    let read = rpc.response_with_budget(
                        &url,
                        "getMultipleAccounts",
                        &params,
                        &remaining,
                        "ACCOUNT_SHARD_RESPONSE_BUDGET",
                    );
                    let reply = match deadline {
                        Some(deadline) => match tokio::time::timeout_at(deadline, read).await {
                            Ok(reply) => reply,
                            Err(_) => Err(err("RPC_PROVIDER_DEADLINE")),
                        },
                        None => read.await,
                    };
                    (wave * 8 + offset, reply)
                });
            }
            while let Some(task) = tasks.join_next().await {
                let (index, reply) = task.map_err(|_| err("RPC_ACCOUNT_SHARD_TASK"))?;
                replies.insert(index, reply);
                // Keep the same reply prefix for WAL capture. Once the next
                // ordered read has failed, dropping the task set cancels the rest.
                while let Some(reply) = replies.get(&next) {
                    if reply.is_err() {
                        return Ok(replies);
                    }
                    next += 1;
                }
            }
        }
        Ok(replies)
    }
    async fn block_at(&mut self, ch: &Chain, slot: u64) -> Result<Value> {
        self.call("getBlock", block_params(slot, &ch.confirmation_tag))
            .await
    }

    // Across a gap, check that the same finalized RPC still recognizes the
    // committed block. This is a provider consistency check.
    async fn check_finalized_ancestor(&mut self, ch: &Chain, previous: &BlockRef) -> Result<()> {
        if ch.confirmation_tag != "finalized" || previous.chain_key != ch.key {
            return Err(err("FINALIZED_BASELINE_ANCESTOR_CONFLICT"));
        }
        let slot = previous.number_or_slot;
        let block = self.block_at(ch, slot).await?;
        if block_reference(&ch.key, slot, &block)? != *previous {
            return Err(err("FINALIZED_BASELINE_ANCESTOR_CONFLICT"));
        }
        Ok(())
    }
    /// A provider-declared current bootstrap, not an independent account-bank
    /// proof or historical snapshot. No context chasing or cross-provider merge.
    async fn sharded_accounts(
        &mut self,
        ch: &Chain,
        required: &BTreeSet<String>,
        batch_size: usize,
    ) -> Result<(u64, BTreeMap<String, Value>, Option<Value>)> {
        if ch.confirmation_tag != "finalized" {
            return Err(err("ACCOUNT_SHARDS_REQUIRES_FINALIZED"));
        }
        let clock = crate::raydium::CLOCK;
        let ids = required
            .iter()
            .filter(|id| id.as_str() != clock)
            .cloned()
            .collect::<Vec<_>>();
        // 32 account requests plus genesis and two anchors: at most 35 calls.
        let mut options = json!({"encoding":"base64","commitment":"finalized"});
        if let Some(floor) = self.min_shard_slot {
            options["minContextSlot"] = floor.into();
        }
        let keys_per_shard = batch_size - 1;
        if ids.len() > MAX_ACCOUNT_SHARDS * keys_per_shard {
            return Err(err("ACCOUNT_SHARD_COUNT_LIMIT"));
        }
        let mut remaining = self.max_bytes;
        let mut slot = None;
        let mut guard = None;
        let mut anchor = None;
        let mut accounts = BTreeMap::new();
        let parts = ids.chunks(keys_per_shard);
        let requests = parts
            .clone()
            .map(|part| {
                let requested = part
                    .iter()
                    .map(String::as_str)
                    .chain(std::iter::once(clock))
                    .collect::<Vec<_>>();
                json!([requested, &options])
            })
            .collect::<Vec<_>>();
        let mut prefetched = BTreeMap::new();
        if ch.solana_rpc_account_batch_size.is_some() {
            prefetched = self.prefetch_account_shards(&requests).await?;
        }
        for (index, (part, params)) in parts.zip(requests).enumerate() {
            let (result, bytes) = if let Some(reply) = prefetched.remove(&index) {
                // Preserve the WAL order used by sequential acquisition and legacy replays.
                self.record_response("getMultipleAccounts", &params, reply?)
                    .await?
            } else {
                self.call_capped(
                    "getMultipleAccounts",
                    params,
                    remaining,
                    "ACCOUNT_SHARD_RESPONSE_BUDGET",
                )
                .await?
            };
            remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| err("ACCOUNT_SHARD_RESPONSE_BUDGET"))?;
            let current = result["context"]["slot"]
                .as_u64()
                .ok_or_else(|| err("ACCOUNT_CONTEXT_MISSING"))?;
            if self.min_shard_slot.is_some_and(|floor| current < floor)
                || slot.is_some_and(|slot| slot != current)
            {
                self.next_shard_floor = Some(
                    current.max(slot.unwrap_or(0)).max(self.min_shard_slot.unwrap_or(0)),
                );
                return Err(err("ACCOUNT_SHARD_CONTEXT_MISMATCH"));
            }
            let mut values = result["value"]
                .as_array()
                .ok_or_else(|| err("ACCOUNT_DATA_MISSING"))?
                .clone();
            if values.len() != part.len() + 1 {
                return Err(err("ACCOUNT_BATCH_INCOMPLETE"));
            }
            let clock_value = values
                .pop()
                .ok_or_else(|| err("ACCOUNT_SHARD_CLOCK_INVALID"))?;
            let bank_timestamp = validate_shard_clock(&clock_value, current)?;
            if guard
                .as_ref()
                .is_some_and(|previous| previous != &clock_value)
            {
                return Err(err("ACCOUNT_SHARD_CLOCK_CHANGED"));
            }
            if slot.is_none() {
                let block = self.block_at(ch, current).await?;
                let (_, _, block_timestamp) = validate_bank_anchor(&block, current)?;
                if bank_timestamp != block_timestamp {
                    return Err(err("ACCOUNT_SHARD_BLOCK_TIME_MISMATCH"));
                }
                anchor = Some(block);
                slot = Some(current);
                guard = Some(clock_value.clone());
                accounts.insert(clock.into(), clock_value);
            }
            for (id, value) in part.iter().cloned().zip(values) {
                if accounts.insert(id, value).is_some() {
                    return Err(err("ACCOUNT_SHARD_COVERAGE"));
                }
            }
        }
        if accounts.len() != required.len() + usize::from(!required.contains(clock))
            || !required.iter().all(|id| accounts.contains_key(id))
        {
            return Err(err("ACCOUNT_SHARD_COVERAGE"));
        }
        Ok((
            slot.ok_or_else(|| err("EMPTY_POOL_SCOPE"))?,
            accounts,
            anchor,
        ))
    }
    async fn baseline_at(&mut self, ch: &Chain) -> Result<(Snapshot, Option<u64>)> {
        let genesis = self.call("getGenesisHash", json!([])).await?;
        if genesis.as_str() != Some(&ch.genesis_hash) {
            return Err(err("RPC_WRONG_GENESIS"));
        }
        if ch.pools.is_empty() {
            return Err(err("EMPTY_POOL_SCOPE"));
        }
        let attempt = self.read_baseline(ch, None).await?;
        let attempt = match attempt {
            BaselineAttempt::Recenter { chain, observation } => {
                self.read_baseline(&chain, Some(observation)).await?
            }
            complete => complete,
        };
        match attempt {
            BaselineAttempt::Complete(snapshot, parent) => Ok((snapshot, parent)),
            BaselineAttempt::Recenter { .. } => Err(err("TICK_WINDOW_UNPROVEN")),
        }
    }

    async fn read_baseline(
        &mut self,
        ch: &Chain,
        observation: Option<TickWindowObservation>,
    ) -> Result<BaselineAttempt> {
        let mut ids = BTreeSet::new();
        let mut creator_ids = BTreeSet::new();
        let mut meteora_ids = BTreeSet::new();
        let mut meteora_arrays = BTreeSet::new();
        let mut pump_ids = BTreeSet::new();
        let mut clmm_ids = BTreeSet::new();
        let mut clmm_arrays = BTreeSet::new();
        let mut archived_ids = BTreeSet::new();
        let mut orca_ids = BTreeSet::new();
        let mut orca_oracles = BTreeSet::new();
        let mut adaptive_oracles = BTreeSet::new();
        let mut sparse_orca_arrays = BTreeSet::new();
        for (index, p) in ch.pools.iter().enumerate() {
            self.failed_pool = Some(index);
            match p.protocol.as_str() {
                xone_domain::pump::PROFILE
                | xone_domain::pump::MIGRATION_PROFILE
                | xone_domain::pump_amm::PROFILE
                | xone_domain::pump_amm::BOOST_PROFILE => {
                    pump_ids.extend(crate::pump::required_accounts(p)?);
                }
                xone_domain::meteora::PROFILE
                | xone_domain::meteora_token2022::PROFILE
                | xone_domain::meteora::ORDERS_PROFILE
                | xone_domain::meteora::REWARDS_PROFILE
                | xone_domain::meteora::BITMAP_PROFILE
                | xone_domain::meteora::ONLY_Y_PROFILE => {
                    meteora_ids.extend(crate::meteora::required_accounts(p)?);
                    meteora_arrays.extend(crate::meteora::array_ids(p).iter().cloned());
                }
                "raydium-clmm-static"
                | "raydium-clmm-token-fee"
                | "raydium-clmm-bitmap"
                | "raydium-clmm-custom-seed"
                | "raydium-clmm-rewards"
                | "raydium-clmm-dynamic"
                | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                | xone_domain::raydium_clmm::ADVANCED_PROFILE => {
                    let required = crate::raydium_clmm::required_accounts(p)?;
                    clmm_arrays.extend(
                        crate::raydium_clmm::tick_array_ids(p, &required).iter().cloned(),
                    );
                    clmm_ids.extend(required);
                }
                "orca-whirlpools-static"
                | "orca-whirlpools-rewards"
                | "orca-whirlpools-adaptive"
                | "orca-whirlpools-adaptive-rewards"
                | "orca-whirlpools-adaptive-dynamic"
                | xone_domain::orca_token_2022::PROFILE => {
                    if crate::orca::has_adaptive_oracle(&p.protocol) {
                        adaptive_oracles.insert(crate::orca::oracle_address(p)?);
                    }
                    let required = crate::orca::required_accounts(p)?;
                    sparse_orca_arrays.extend(
                        crate::orca::sparse_array_ids(p, &required).iter().cloned(),
                    );
                    orca_ids.extend(required);
                    orca_oracles.insert(crate::orca::oracle_address(p)?);
                }
                xone_domain::raydium::PROFILE | xone_domain::raydium::LEGACY_PROFILE => {
                    creator_ids.extend(crate::raydium::bank_accounts(
                        p,
                        ch.solana_capture_execution_accounts,
                    )?);
                }
                "raydium-cpmm"
                    if p.program_id == CPMM_PROGRAM
                        && p.accounts.len() == 6
                        && p.accounts[0] == p.id =>
                {
                    archived_ids.extend(p.accounts.iter().cloned());
                }
                _ => return Err(err("PROTOCOL_LAYOUT_UNSUPPORTED")),
            }
        }
        self.failed_pool = None;
        ids.extend(creator_ids.iter().cloned());
        ids.extend(meteora_ids.iter().cloned());
        ids.extend(pump_ids.iter().cloned());
        ids.extend(clmm_ids.iter().cloned());
        ids.extend(archived_ids.iter().cloned());
        ids.extend(orca_ids.iter().cloned());
        let batch_size = ch.solana_rpc_account_batch_size.unwrap_or(100);
        let sharded = ids.len() > batch_size;
        let (slot, values, initial_anchor) = if sharded {
            self.sharded_accounts(ch, &ids, batch_size).await?
        } else {
            let ids = ids.into_iter().collect::<Vec<_>>();
            let mut options = json!({"encoding":"base64","commitment":ch.confirmation_tag});
            if let Some(floor) = self.min_shard_slot {
                options["minContextSlot"] = floor.into();
            }
            let result = self
                .call(
                    "getMultipleAccounts",
                    json!([ids, options]),
                )
                .await?;
            let slot = result["context"]["slot"]
                .as_u64()
                .ok_or_else(|| err("ACCOUNT_CONTEXT_MISSING"))?;
            if self.min_shard_slot.is_some_and(|floor| slot < floor) {
                return Err(err("ACCOUNT_CONTEXT_BEFORE_FINALIZED"));
            }
            let values = result["value"]
                .as_array()
                .ok_or_else(|| err("ACCOUNT_DATA_MISSING"))?;
            if values.len() != ids.len() {
                return Err(err("ACCOUNT_BATCH_INCOMPLETE"));
            }
            (
                slot,
                ids.into_iter()
                    .zip(values.iter().cloned())
                    .collect::<BTreeMap<_, _>>(),
                None,
            )
        };
        // Executable proof accounts belong to the pinned decoders. The archive
        // decoder retains its strict non-executable Account contract.
        let accounts = archived_ids
            .iter()
            .map(|id| {
                Ok((
                    id.clone(),
                    self.dependency(ch, id, Account::decode(&values[id]))?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        if let Some(observed) = &observation {
            if slot < observed.slot {
                return Err(err("TICK_WINDOW_CONTEXT_REGRESSED"));
            }
        } else if !clmm_ids.is_empty() || !orca_ids.is_empty() {
            // Re-read the complete scope at one bank after changing any tick PDA.
            // The initial account response remains in the WAL for deterministic replay.
            let mut updated = None;
            for (index, pool) in ch.pools.iter().enumerate() {
                let raydium = xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol);
                let orca = crate::orca::supports_profile(&pool.protocol);
                if !raydium && !orca {
                    continue;
                }
                let state = self.dependency(
                    ch,
                    &pool.id,
                    crate::raydium::RpcAccount::decode(&values[&pool.id]),
                )?;
                let starts = if raydium {
                    crate::raydium_clmm::refreshed_tick_window(pool, &state)
                } else {
                    crate::orca::refreshed_tick_window(pool, &state)
                };
                if let Some(starts) = self.dependency(ch, &pool.id, starts)? {
                    let adjusted = &mut updated.get_or_insert_with(|| ch.clone()).pools[index];
                    let window = if raydium {
                        adjusted
                            .raydium_clmm
                            .as_mut()
                            .map(|cfg| &mut cfg.tick_array_starts)
                    } else {
                        adjusted
                            .orca_whirlpool
                            .as_mut()
                            .map(|cfg| &mut cfg.tick_array_starts)
                    };
                    *window.ok_or_else(|| err("TICK_WINDOW_CONFIG_REQUIRED"))? = starts;
                }
            }
            if let Some(chain) = updated {
                return Ok(BaselineAttempt::Recenter {
                    chain,
                    observation: TickWindowObservation {
                        slot,
                        anchor: initial_anchor,
                    },
                });
            }
        }
        let clmm_accounts = clmm_ids
            .iter()
            .map(|id| {
                let value = &values[id];
                let absent = clmm_arrays.contains(id) && value.is_null();
                Ok((
                    id.clone(),
                    self.dependency(
                        ch,
                        id,
                        crate::raydium_clmm::decode_rpc_account(value, absent),
                    )?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let creator_accounts = creator_ids
            .iter()
            .map(|id| {
                let decoded = crate::raydium::RpcAccount::decode(&values[id]);
                Ok((id.clone(), self.dependency(ch, id, decoded)?))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let orca_accounts = orca_ids
            .iter()
            .map(|id| {
                let oracle = if orca_oracles.contains(id) {
                    id.as_str()
                } else {
                    ""
                };
                let decoded = if adaptive_oracles.contains(id) {
                    crate::orca::decode_adaptive_rpc_account(&values[id])
                } else {
                    crate::orca::decode_rpc_account_with_sparse(
                        id,
                        oracle,
                        &values[id],
                        sparse_orca_arrays.contains(id),
                    )
                };
                Ok((id.clone(), self.dependency(ch, id, decoded)?))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let pump_accounts = pump_ids
            .iter()
            .map(|id| {
                let decoded = crate::pump::decode_account(&values[id]);
                Ok((id.clone(), self.dependency(ch, id, decoded)?))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let meteora_accounts = meteora_ids
            .iter()
            .map(|id| {
                let value = &values[id];
                let account = if meteora_arrays.contains(id) && value.is_null() {
                    crate::raydium::RpcAccount::absent()
                } else {
                    self.dependency(ch, id, crate::raydium::RpcAccount::decode(value))?
                };
                Ok((id.clone(), account))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let pinned_bank = sharded
            || !pump_ids.is_empty()
            || !meteora_ids.is_empty()
            || !creator_ids.is_empty()
            || !orca_ids.is_empty()
            || !clmm_ids.is_empty();
        // minContextSlot is intentionally not used as an exact historical account selector.
        let block = match initial_anchor {
            Some(block) => block,
            None => self.block_at(ch, slot).await?,
        };
        if observation.is_some_and(|observed| {
            slot < observed.slot
                || observed.slot == slot
                    && observed
                        .anchor
                        .is_some_and(|anchor| !same_bank_anchor(&anchor, &block))
        }) {
            return Err(err("TICK_WINDOW_BANK_CONFLICT"));
        }
        let timestamp = block["blockTime"]
            .as_u64()
            .ok_or_else(|| err("BLOCK_TIME_MISSING"))?
            .checked_mul(1000)
            .ok_or_else(|| err("TIMESTAMP_OVERFLOW"))?;
        let bank = block["blockhash"]
            .as_str()
            .ok_or_else(|| err("BLOCK_HASH_MISSING"))?;
        let parent = block["previousBlockhash"]
            .as_str()
            .ok_or_else(|| err("BLOCK_PARENT_MISSING"))?;
        if pinned_bank {
            validate_bank_anchor(&block, slot)?;
        }
        let mut pools = Vec::new();
        // Semantic decoders inspect a complete account map. The pool being
        // visited cannot identify an error in shared clock, program or mint
        // state. Only an isolated scope can be attributed without a key.
        self.failed_pool = (ch.pools.len() == 1).then_some(0);
        for p in &ch.pools {
            pools.push(
                if matches!(
                    p.protocol.as_str(),
                    "raydium-clmm-static"
                        | "raydium-clmm-token-fee"
                        | "raydium-clmm-bitmap"
                        | "raydium-clmm-custom-seed"
                        | "raydium-clmm-rewards"
                        | "raydium-clmm-dynamic"
                        | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                        | xone_domain::raydium_clmm::ADVANCED_PROFILE
                ) {
                    crate::raydium_clmm::decode_raydium_clmm(ch, p, &clmm_accounts, slot)?
                } else if p.protocol == "orca-whirlpools-static"
                    || p.protocol == "orca-whirlpools-rewards"
                    || p.protocol == "orca-whirlpools-adaptive"
                    || p.protocol == "orca-whirlpools-adaptive-rewards"
                    || p.protocol == "orca-whirlpools-adaptive-dynamic"
                    || p.protocol == xone_domain::orca_token_2022::PROFILE
                {
                    crate::orca::decode_orca_whirlpool(ch, p, &orca_accounts, slot)?
                } else if matches!(
                    p.protocol.as_str(),
                    xone_domain::pump::PROFILE
                        | xone_domain::pump::MIGRATION_PROFILE
                        | xone_domain::pump_amm::PROFILE
                        | xone_domain::pump_amm::BOOST_PROFILE
                ) {
                    crate::pump::decode(ch, p, &pump_accounts, slot)?
                } else if xone_domain::meteora::supports_profile(&p.protocol) {
                    crate::meteora::decode(ch, p, &meteora_accounts, slot)?
                } else if xone_domain::raydium::adapter(&p.protocol).is_some() {
                    crate::raydium::decode_raydium_cpmm(ch, p, &creator_accounts, slot)?
                } else {
                    decode_cpmm_at(ch, p, &accounts, timestamp / 1000)?
                },
            );
        }
        self.failed_pool = None;
        if pinned_bank {
            let after = self
                .call(
                    "getBlock",
                    json!([slot,{
                        "commitment":"finalized","transactionDetails":"none","rewards":false,
                        "maxSupportedTransactionVersion":0
                    }]),
                )
                .await?;
            if !same_bank_anchor(&block, &after) {
                return Err(err("ACCOUNT_BANK_ANCHOR_CHANGED"));
            }
        }
        let adapters = pools
            .iter()
            .map(|p| p.adapter_version.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let scope = scope_hash(&pools)?;
        let snapshot = Snapshot {
            reference: SnapshotRef {
                block: BlockRef {
                    chain_key: ch.key.clone(),
                    number_or_slot: slot,
                    hash: bank.into(),
                    parent_hash: parent.into(),
                    timestamp_ms: timestamp,
                },
                canonical_epoch: 1,
                journal_seq: 1,
                schema_version: 1,
                adapter_set_hash: hash(&adapters)?,
                online_generation: 1,
                scope_hash: scope,
                writer_epoch: 1,
                owner_service: ch.owner_service.clone(),
                owner_assignment_version: ch.assignment_version,
            },
            pools,
            source: if sharded {
                "RPC_SAME_FINALIZED_CONTEXT_SHARDS"
            } else {
                "RPC_CONTEXT_SLOT_ACCOUNTS"
            }
            .into(),
            history_gaps: Vec::new(),
            history_gap_archive: None,
        };
        Ok(BaselineAttempt::Complete(
            snapshot,
            block["parentSlot"].as_u64(),
        ))
    }
}
fn same_bank_anchor(left: &Value, right: &Value) -> bool {
    ["blockhash", "previousBlockhash", "parentSlot", "blockTime"]
        .into_iter()
        .all(|field| left[field] == right[field])
}

fn validate_bank_anchor(block: &Value, slot: u64) -> Result<(&str, &str, u64)> {
    let timestamp_ms = block["blockTime"]
        .as_u64()
        .ok_or_else(|| err("BLOCK_TIME_MISSING"))?
        .checked_mul(1000)
        .ok_or_else(|| err("TIMESTAMP_OVERFLOW"))?;
    let hash = block["blockhash"]
        .as_str()
        .ok_or_else(|| err("BLOCK_HASH_MISSING"))?;
    let parent = block["previousBlockhash"]
        .as_str()
        .ok_or_else(|| err("BLOCK_PARENT_MISSING"))?;
    if block["parentSlot"]
        .as_u64()
        .is_none_or(|parent| parent >= slot)
    {
        return Err(err("BLOCK_PARENT_SLOT_INVALID"));
    }
    xone_domain::raydium::validate_pubkey(hash)?;
    xone_domain::raydium::validate_pubkey(parent)?;
    if hash == parent {
        return Err(err("BLOCK_PARENT_HASH_INVALID"));
    }
    Ok((hash, parent, timestamp_ms))
}
fn validate_shard_clock(value: &Value, slot: u64) -> Result<u64> {
    let clock = crate::raydium::RpcAccount::decode(value)
        .map_err(|_| err("ACCOUNT_SHARD_CLOCK_INVALID"))?;
    if clock.owner != "Sysvar1111111111111111111111111111111111111"
        || clock.executable
        || clock.data.len() != 40
        || u64_at(&clock.data, 0)? != slot
    {
        return Err(err("ACCOUNT_SHARD_CLOCK_INVALID"));
    }
    let timestamp = i64::from_le_bytes(
        clock.data[32..40]
            .try_into()
            .map_err(|_| err("ACCOUNT_SHARD_CLOCK_INVALID"))?,
    );
    u64::try_from(timestamp)
        .ok()
        .and_then(|seconds| seconds.checked_mul(1000))
        .ok_or_else(|| err("ACCOUNT_SHARD_CLOCK_INVALID"))
}
#[derive(Clone)]
pub struct Account {
    pub owner: String,
    pub data: Vec<u8>,
}
impl Account {
    fn decode(v: &Value) -> Result<Self> {
        let owner = v["owner"]
            .as_str()
            .ok_or_else(|| err("ACCOUNT_MISSING"))?
            .to_owned();
        if v["executable"] != false {
            return Err(err("ACCOUNT_EXECUTABLE_UNEXPECTED"));
        }
        let data = crate::raydium::decode_rpc_account_data(v)?;
        Ok(Self { owner, data })
    }
}
fn u64_at(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| err("ACCOUNT_LAYOUT"))?;
    Ok(u64::from_le_bytes(
        bytes.try_into().map_err(|_| err("ACCOUNT_LAYOUT"))?,
    ))
}
fn key_at(data: &[u8], offset: usize) -> Result<String> {
    Ok(bs58::encode(
        data.get(offset..offset + 32)
            .ok_or_else(|| err("ACCOUNT_LAYOUT"))?,
    )
    .into_string())
}
/// Decode archived data without a bank timestamp; only pools with zero open time qualify.
pub fn decode_cpmm(
    ch: &Chain,
    p: &xone_config::PoolConfig,
    accounts: &BTreeMap<String, Account>,
) -> Result<xone_domain::Pool> {
    decode_cpmm_at(ch, p, accounts, 0)
}

/// Decode the archived layout with its opening time checked against the account bank.
pub fn decode_cpmm_at(
    ch: &Chain,
    p: &xone_config::PoolConfig,
    accounts: &BTreeMap<String, Account>,
    bank_timestamp_seconds: u64,
) -> Result<xone_domain::Pool> {
    if p.accounts.len() != 6 || p.program_id != CPMM_PROGRAM {
        return Err(err("PROTOCOL_LAYOUT_UNSUPPORTED"));
    }
    let get = |i: usize| {
        accounts
            .get(&p.accounts[i])
            .ok_or_else(|| err("ACCOUNT_DEPENDENCY_MISSING"))
    };
    let state = get(0)?;
    let v0 = get(1)?;
    let v1 = get(2)?;
    let cfg = get(3)?;
    let m0 = get(4)?;
    let m1 = get(5)?;
    if state.owner != CPMM_PROGRAM
        || cfg.owner != CPMM_PROGRAM
        || state.data.len() != 637
        || state.data[..8] != [247, 237, 227, 245, 215, 195, 222, 70]
        || cfg.data.len() != 236
        || cfg.data[..8] != [218, 244, 33, 104, 203, 203, 43, 111]
    {
        return Err(err("PROGRAM_VERSION_UNSUPPORTED"));
    }
    // Current programs repurpose archive padding for creator modes, rates, and balances.
    // Matching lengths/discriminators alone cannot establish the archived semantics.
    if state.data[389..].iter().any(|byte| *byte != 0)
        || cfg.data[108..].iter().any(|byte| *byte != 0)
    {
        return Err(err("PROGRAM_VERSION_UNSUPPORTED"));
    }
    if key_at(&state.data, 8)? != p.accounts[3]
        || key_at(&state.data, 72)? != p.accounts[1]
        || key_at(&state.data, 104)? != p.accounts[2]
        || key_at(&state.data, 168)? != p.token0
        || key_at(&state.data, 200)? != p.token1
        || p.accounts[4] != p.token0
        || p.accounts[5] != p.token1
    {
        return Err(err("POOL_ACCOUNT_IDENTITY"));
    }
    if state.data[329] & 4 != 0 {
        return Err(err("POOL_SWAP_DISABLED"));
    }
    if u64_at(&state.data, 373)? > bank_timestamp_seconds {
        return Err(err("POOL_NOT_OPEN"));
    }
    for (vault, mint, expected, offset) in [(v0, m0, &p.token0, 232), (v1, m1, &p.token1, 264)] {
        if vault.owner != TOKEN_PROGRAM
            || mint.owner != TOKEN_PROGRAM
            || key_at(&state.data, offset)? != TOKEN_PROGRAM
            || vault.data.len() != 165
            || mint.data.len() != 82
            || vault.data[108] != 1
            || mint.data[45] != 1
            || key_at(&vault.data, 0)? != *expected
        {
            return Err(err("TOKEN_EXTENSION_OR_LAYOUT_UNSUPPORTED"));
        }
    }
    let fee = u64_at(&cfg.data, 12)?;
    if fee >= 1_000_000 {
        return Err(err("INVALID_FEE"));
    }
    let r0 = u64_at(&v0.data, 64)?
        .checked_sub(
            u64_at(&state.data, 341)?
                .checked_add(u64_at(&state.data, 357)?)
                .ok_or_else(|| err("FEE_OVERFLOW"))?,
        )
        .ok_or_else(|| err("RESERVE_UNDERFLOW"))?;
    let r1 = u64_at(&v1.data, 64)?
        .checked_sub(
            u64_at(&state.data, 349)?
                .checked_add(u64_at(&state.data, 365)?)
                .ok_or_else(|| err("FEE_OVERFLOW"))?,
        )
        .ok_or_else(|| err("RESERVE_UNDERFLOW"))?;
    Ok(xone_domain::Pool::from(xone_domain::PoolData {
        trident_constant_product: None,
        pancake_bsc_lm: None,
        pancake_lm: None,
        slipstream_context: None,
        lfj: None,
        meteora: None,
        pump: None,
        infinity_bin: None,
        orca_whirlpool: None,
        raydium_clmm: None,
        v2: None,
        v3: None,
        stable: None,
        weighted: None,
        multi_asset: None,
        singleton_advanced: None,
        singleton_cl: None,
        raydium_cpmm: None,
        chain_key: ch.key.clone(),
        pool_id: p.id.clone(),
        protocol: "raydium-cpmm".into(),
        token0: p.token0.clone(),
        token1: p.token1.clone(),
        reserve0: Amount::checked(r0.into())?,
        reserve1: Amount::checked(r1.into())?,
        fee_numerator: fee,
        fee_denominator: 1_000_000,
        adapter_version: "raydium-cpmm/archive-v1".into(),
        token_behavior: "standard".into(),
    }))
}
pub fn skipped_slots(
    from: u64,
    to: u64,
    first_available: u64,
    present: &[u64],
) -> Result<Vec<u64>> {
    if from > to || to - from > 10000 || from < first_available {
        return Err(err("SLOT_RANGE_NOT_PROVABLE"));
    }
    let mut seen = BTreeSet::new();
    for s in present {
        if *s < from || *s > to || !seen.insert(*s) {
            return Err(err("INVALID_SLOT_RANGE_RESPONSE"));
        }
    }
    Ok((from..=to).filter(|s| !seen.contains(s)).collect())
}

fn unique_dependency_owner(ch: &Chain, id: &str) -> Option<usize> {
    let mut scope = ch.clone();
    let pools = std::mem::take(&mut scope.pools);
    let mut owner = None;
    for (index, pool) in pools.into_iter().enumerate() {
        scope.pools.push(pool);
        if required_scope(&scope).ok()?.contains(id) && owner.replace(index).is_some() {
            return None;
        }
        scope.pools.clear();
    }
    owner
}

/// Exact dependency closure for the currently admitted catalog, including
/// executable/programdata, token, clock, oracle and tick-array dependencies.
pub fn required_scope(ch: &Chain) -> Result<BTreeSet<String>> {
    let mut ids = BTreeSet::new();
    for p in &ch.pools {
        match p.protocol.as_str() {
            xone_domain::pump::PROFILE
            | xone_domain::pump::MIGRATION_PROFILE
            | xone_domain::pump_amm::PROFILE
            | xone_domain::pump_amm::BOOST_PROFILE => {
                ids.extend(crate::pump::required_accounts(p)?)
            }
            xone_domain::meteora::PROFILE
            | xone_domain::meteora_token2022::PROFILE
            | xone_domain::meteora::ORDERS_PROFILE
            | xone_domain::meteora::REWARDS_PROFILE
            | xone_domain::meteora::BITMAP_PROFILE
            | xone_domain::meteora::ONLY_Y_PROFILE => {
                ids.extend(crate::meteora::required_accounts(p)?)
            }
            "raydium-clmm-static"
            | "raydium-clmm-token-fee"
            | "raydium-clmm-bitmap"
            | "raydium-clmm-custom-seed"
            | "raydium-clmm-rewards"
            | "raydium-clmm-dynamic"
            | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
            | xone_domain::raydium_clmm::ADVANCED_PROFILE => {
                ids.extend(crate::raydium_clmm::required_accounts(p)?);
                if ch.solana_capture_execution_accounts {
                    let token_2022 = xone_domain::spl_token_2022::PROGRAM;
                    ids.extend([
                        token_2022.into(),
                        crate::token_program::programdata_address(token_2022)?,
                        EXECUTION_MEMO_PROGRAM.into(),
                    ]);
                }
            }
            "orca-whirlpools-static"
            | "orca-whirlpools-rewards"
            | "orca-whirlpools-adaptive"
            | "orca-whirlpools-adaptive-rewards"
            | "orca-whirlpools-adaptive-dynamic"
            | xone_domain::orca_token_2022::PROFILE => {
                ids.extend(crate::orca::required_accounts(p)?);
                if ch.solana_capture_execution_accounts {
                    ids.insert(EXECUTION_MEMO_PROGRAM.into());
                }
            }
            xone_domain::raydium::PROFILE | xone_domain::raydium::LEGACY_PROFILE => {
                ids.extend(crate::raydium::bank_accounts(
                    p,
                    ch.solana_capture_execution_accounts,
                )?);
            }
            "raydium-cpmm"
                if p.program_id == CPMM_PROGRAM
                    && p.accounts.len() == 6
                    && p.accounts[0] == p.id =>
            {
                ids.extend(p.accounts.iter().cloned())
            }
            _ => return Err(err("PROTOCOL_LAYOUT_UNSUPPORTED")),
        }
    }
    Ok(ids)
}
pub(crate) fn bank_account_value(account: &crate::stream::AccountUpdate) -> Value {
    json!({
        "owner": bs58::encode(account.owner).into_string(),
        "lamports": account.lamports,
        "executable": account.executable,
        "rentEpoch": account.rent_epoch,
        "data": [STANDARD.encode(&account.data), "base64"]
    })
}

/// Decode only independently verified, complete bank accounts. No RPC context
/// conversion occurs at this boundary; all ordinary protocol pin checks still run.
pub fn snapshot_from_bank(
    ch: &Chain,
    bank: &crate::stream::CommittedBank,
    timestamp_ms: u64,
) -> Result<Snapshot> {
    decode_bank_scope(ch, bank, timestamp_ms, true)
}

pub(crate) fn snapshot_from_archived_bank(
    ch: &Chain,
    bank: &crate::stream::CommittedBank,
    timestamp_ms: u64,
) -> Result<Snapshot> {
    decode_bank_scope(ch, bank, timestamp_ms, false)
}

pub(crate) fn filter_discovered_pools(
    chain: &mut Chain,
    bank: &crate::stream::CommittedBank,
    timestamp_ms: u64,
    discovered: &BTreeMap<String, u64>,
) {
    if discovered.is_empty() {
        return;
    }
    let mut isolated = chain.clone();
    isolated.pools.clear();
    chain.pools.retain(|pool| {
        let Some(qualified_at) = discovered.get(&pool.id) else {
            return true;
        };
        if bank.bank.slot <= *qualified_at {
            return false;
        }
        isolated.pools.push(pool.clone());
        let decoded = decode_bank_scope(&isolated, bank, timestamp_ms, false);
        isolated.pools.clear();
        decoded.is_ok()
    });
}

pub(crate) fn committed_bank_block(
    chain_key: &str,
    bank: &crate::stream::CommittedBank,
    timestamp_ms: u64,
) -> Result<BlockRef> {
    if bank.block_time.is_some_and(|time| {
        u64::try_from(time).ok() != Some(timestamp_ms / 1000)
    }) {
        return Err(err("BANK_BLOCK_TIME_MISMATCH"));
    }
    Ok(BlockRef {
        chain_key: chain_key.into(),
        number_or_slot: bank.bank.slot,
        hash: bank.blockhash.clone(),
        parent_hash: bank.parent.blockhash.clone(),
        timestamp_ms,
    })
}

fn decode_bank_scope(
    ch: &Chain,
    bank: &crate::stream::CommittedBank,
    timestamp_ms: u64,
    exact_scope: bool,
) -> Result<Snapshot> {
    let block = committed_bank_block(&ch.key, bank, timestamp_ms)?;
    let required = required_scope(ch)?;
    let values = bank
        .accounts
        .iter()
        .filter_map(|(id, account)| {
            let address = bs58::encode(id).into_string();
            (exact_scope || required.contains(&address))
                .then(|| (address, bank_account_value(account)))
        })
        .collect::<BTreeMap<_, _>>();
    if !required.iter().eq(values.keys()) {
        return Err(err("BANK_SCOPE_INCOMPLETE"));
    }
    let mut pools = Vec::new();
    for p in &ch.pools {
        let pool = match p.protocol.as_str() {
            xone_domain::pump::PROFILE
            | xone_domain::pump::MIGRATION_PROFILE
            | xone_domain::pump_amm::PROFILE
            | xone_domain::pump_amm::BOOST_PROFILE => {
                let a = crate::pump::required_accounts(p)?
                    .into_iter()
                    .map(|id| Ok((id.clone(), crate::pump::decode_account(&values[&id])?)))
                    .collect::<Result<BTreeMap<_, _>>>()?;
                crate::pump::decode(ch, p, &a, bank.bank.slot)?
            }
            xone_domain::meteora::PROFILE
            | xone_domain::meteora_token2022::PROFILE
            | xone_domain::meteora::ORDERS_PROFILE
            | xone_domain::meteora::REWARDS_PROFILE
            | xone_domain::meteora::BITMAP_PROFILE
            | xone_domain::meteora::ONLY_Y_PROFILE => {
                let a = crate::meteora::required_accounts(p)?
                    .into_iter()
                    .map(|k| {
                        let value = &values[&k];
                        let account = if crate::meteora::array_ids(p).contains(&k)
                            && value["lamports"].as_u64() == Some(0)
                        {
                            crate::raydium::RpcAccount::absent()
                        } else {
                            crate::raydium::RpcAccount::decode(value)?
                        };
                        Ok((k, account))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                crate::meteora::decode(ch, p, &a, bank.bank.slot)?
            }
            "raydium-clmm-static"
            | "raydium-clmm-token-fee"
            | "raydium-clmm-bitmap"
            | "raydium-clmm-custom-seed"
            | "raydium-clmm-rewards"
            | "raydium-clmm-dynamic"
            | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
            | xone_domain::raydium_clmm::ADVANCED_PROFILE => {
                let required = crate::raydium_clmm::required_accounts(p)?;
                let arrays = crate::raydium_clmm::tick_array_ids(p, &required);
                let a = required
                    .iter()
                    .map(|k| {
                        let value = &values[k];
                        let absent = arrays.contains(k) && value["lamports"].as_u64() == Some(0);
                        let decoded = crate::raydium_clmm::decode_rpc_account(value, absent)?;
                        Ok((k.clone(), decoded))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                crate::raydium_clmm::decode_raydium_clmm(ch, p, &a, bank.bank.slot)?
            }
            xone_domain::raydium::PROFILE | xone_domain::raydium::LEGACY_PROFILE => {
                let a = crate::raydium::bank_accounts(p, ch.solana_capture_execution_accounts)?
                    .into_iter()
                    .map(|k| {
                        let decoded = crate::raydium::RpcAccount::decode(&values[&k])?;
                        Ok((k, decoded))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                crate::raydium::decode_raydium_cpmm(ch, p, &a, bank.bank.slot)?
            }
            "orca-whirlpools-static"
            | "orca-whirlpools-rewards"
            | "orca-whirlpools-adaptive"
            | "orca-whirlpools-adaptive-rewards"
            | "orca-whirlpools-adaptive-dynamic"
            | xone_domain::orca_token_2022::PROFILE => {
                let oracle = crate::orca::oracle_address(p)?;
                let adaptive = crate::orca::has_adaptive_oracle(&p.protocol);
                let required = crate::orca::required_accounts(p)?;
                let sparse = crate::orca::sparse_array_ids(p, &required);
                let a = required
                    .iter()
                    .map(|k| {
                        let v = &values[k];
                        let sparse_array = sparse.contains(k);
                        // Keep the tombstone in the proven bank. Decode its
                        // absent account semantics only for optional accounts.
                        let optional = sparse_array || (!adaptive && k == &oracle);
                        let v = if optional && v["lamports"].as_u64() == Some(0) {
                            &Value::Null
                        } else {
                            v
                        };
                        Ok((
                            k.clone(),
                            if adaptive && k == &oracle {
                                crate::orca::decode_adaptive_rpc_account(v)?
                            } else {
                                crate::orca::decode_rpc_account_with_sparse(
                                    k,
                                    if k == &oracle { &oracle } else { "" },
                                    v,
                                    sparse_array,
                                )?
                            },
                        ))
                    })
                    .collect::<Result<BTreeMap<_, _>>>()?;
                crate::orca::decode_orca_whirlpool(ch, p, &a, bank.bank.slot)?
            }
            "raydium-cpmm" => {
                let a = p
                    .accounts
                    .iter()
                    .map(|k| Ok((k.clone(), Account::decode(&values[k])?)))
                    .collect::<Result<BTreeMap<_, _>>>()?;
                decode_cpmm_at(ch, p, &a, timestamp_ms / 1000)?
            }
            _ => return Err(err("PROTOCOL_LAYOUT_UNSUPPORTED")),
        };
        pools.push(pool);
    }
    let adapters = pools
        .iter()
        .map(|p| p.adapter_version.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    Ok(Snapshot {
        reference: SnapshotRef {
            block,
            canonical_epoch: 1,
            journal_seq: 1,
            schema_version: 1,
            adapter_set_hash: hash(&adapters)?,
            online_generation: 1,
            scope_hash: scope_hash(&pools)?,
            writer_epoch: 1,
            owner_service: ch.owner_service.clone(),
            owner_assignment_version: ch.assignment_version,
        },
        pools,
        source: "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK_V1".into(),
        history_gaps: vec![],
        history_gap_archive: None,
    })
}

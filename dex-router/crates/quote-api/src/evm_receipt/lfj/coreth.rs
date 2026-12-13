//! Mirrors chain-parser-go/internal/chain/evm/chain_receipts_{header,sae}.go.
//! Starting at Helicon the first header settling an execution commits the
//! ordered receipts of the whole interval, not just that execution block.
use super::super::{
    encode_receipts, keccak256, receipt_bytes, transactions, verify_header_hash,
    verify_receipt_root, ReceiptPayload,
};
use super::{err, json, quantity_u64, rpc, Api, Result, Value, CHAIN, MISMATCH};
use std::collections::{BTreeMap, BTreeSet};

const GRANITE: u64 = 1_763_568_000;
const HELICON: u64 = 1_790_089_200;
const LIMIT: &str = "EVM_NODE_RECEIPT_BODY_LIMIT";
const TAIL: [(&str, Option<usize>); 15] = [
    ("extDataHash", Some(32)),
    ("baseFeePerGas", None),
    ("extDataGasUsed", None),
    ("blockGasCost", None),
    ("blobGasUsed", None),
    ("excessBlobGas", None),
    ("parentBeaconBlockRoot", Some(32)),
    ("timestampMilliseconds", None),
    ("minDelayExcess", None),
    ("targetExponent", None),
    ("minPriceExponent", None),
    ("settledHeight", None),
    ("settledGasUnix", None),
    ("settledGasNumerator", None),
    ("settledExcess", None),
];

fn verify_header(block: &Value, height: u64) -> Result<()> {
    let time = quantity_u64(&block["timestamp"])?;
    if quantity_u64(&block["number"])? != height
        || !block["withdrawalsRoot"].is_null()
        || !block["requestsHash"].is_null()
        || quantity_u64(&block["gasUsed"])? > quantity_u64(&block["gasLimit"])?
        || (time >= GRANITE && quantity_u64(&block["timestampMilliseconds"])? / 1000 != time)
        || (time >= HELICON && quantity_u64(&block["settledHeight"])? >= height)
    {
        return Err(err(MISMATCH));
    }
    let mut len = 4;
    for (i, &(field, width)) in TAIL.iter().enumerate().skip(4) {
        let present = !block[field].is_null();
        if (i >= 7 && i < 9 && present != (time >= GRANITE))
            || (i >= 9 && present != (time >= HELICON))
        {
            return Err(err(MISMATCH));
        }
        if present {
            if width.is_none() {
                quantity_u64(&block[field])?;
            }
            len = i + 1;
        }
    }
    verify_header_hash(block, &TAIL[..len], 4, None)
}

struct Budget(usize);
impl Budget {
    fn charge(&mut self, amount: usize) -> Result<()> {
        self.0 = self.0.checked_sub(amount).ok_or_else(|| err(LIMIT))?;
        Ok(())
    }
    async fn block(&mut self, api: &Api, height: u64) -> Result<Value> {
        let block = rpc(
            api,
            CHAIN,
            "eth_getBlockByNumber",
            json!([format!("0x{height:x}"), false]),
        )
        .await?;
        if block.is_null() {
            return Err(err("EVM_NODE_RECEIPT_BLOCK_UNAVAILABLE"));
        }
        self.charge(serde_json::to_vec(&block).map_err(|_| err(MISMATCH))?.len())?;
        verify_header(&block, height)?;
        Ok(block)
    }
}

pub(super) struct Proof {
    pub block: Value,
    pub state_root: Value,
    pub wire: Vec<u8>,
    pub commitment: Value,
    anchor: u64,
    budget: Budget,
}

impl Proof {
    pub async fn recheck(&mut self, api: &Api) -> Result<()> {
        let target = quantity_u64(&self.block["number"])?;
        if self.budget.block(api, target).await?["hash"] != self.block["hash"]
            || (self.anchor != target
                && self.budget.block(api, self.anchor).await?["hash"]
                    != self.commitment["anchorHash"])
        {
            return Err(err("SNAPSHOT_REORGED"));
        }
        Ok(())
    }
}

fn settled(block: &Value) -> Result<u64> {
    quantity_u64(&block["settledHeight"])
}

// A node tag is an observation, not a consensus proof. Authenticate the
// continuous path to the receipt's settling header, not just its height.
const MAX_FINALITY_DISTANCE: u64 = 64;

struct Path {
    hashes: BTreeMap<u64, Value>,
    budget: Budget,
}

async fn tag(api: &Api, budget: &mut Budget) -> Result<Value> {
    let block = rpc(
        api,
        CHAIN,
        "eth_getBlockByNumber",
        json!(["finalized", false]),
    )
    .await?;
    if block.is_null() {
        return Err(err(MISMATCH));
    }
    budget.charge(serde_json::to_vec(&block).map_err(|_| err(MISMATCH))?.len())?;
    verify_header(&block, quantity_u64(&block["number"])?)?;
    Ok(block)
}

impl Path {
    fn link(parent: &Value, child: &Value) -> Result<()> {
        if child["parentHash"] != parent["hash"]
            || quantity_u64(&child["timestamp"])? < quantity_u64(&parent["timestamp"])?
            || (!parent["settledHeight"].is_null() && settled(child)? < settled(parent)?)
        {
            return Err(err(MISMATCH));
        }
        Ok(())
    }

    async fn read(api: &Api, anchor: u64, hash: &Value) -> Result<Self> {
        let mut budget = Budget(16 * 1024 * 1024);
        let mut child = tag(api, &mut budget).await?;
        let tip = quantity_u64(&child["number"])?;
        if tip.checked_sub(anchor).ok_or_else(|| err(MISMATCH))? > MAX_FINALITY_DISTANCE {
            return Err(err(LIMIT));
        }
        let mut hashes = BTreeMap::from([(tip, child["hash"].clone())]);
        for n in (anchor..tip).rev() {
            let parent = budget.block(api, n).await?;
            Self::link(&parent, &child)?;
            hashes.insert(n, parent["hash"].clone());
            child = parent;
        }
        if child["hash"] != *hash {
            return Err(err(MISMATCH));
        }
        Ok(Self { hashes, budget })
    }

    fn tip(&self) -> Result<u64> {
        self.hashes
            .last_key_value()
            .map(|(&n, _)| n)
            .ok_or_else(|| err(MISMATCH))
    }

    async fn recheck(&mut self, api: &Api, common: u64, anchor: u64) -> Result<()> {
        let tip = self.tip()?;
        let mut latest = tag(api, &mut self.budget).await?;
        let n = quantity_u64(&latest["number"])?;
        if n < tip {
            return Err(err("SNAPSHOT_REORGED"));
        }
        if n - anchor > MAX_FINALITY_DISTANCE {
            return Err(err(LIMIT));
        }
        for height in (tip..n).rev() {
            let parent = self.budget.block(api, height).await?;
            Self::link(&parent, &latest)?;
            latest = parent;
        }
        if latest["hash"] != self.hashes[&tip] {
            return Err(err("SNAPSHOT_REORGED"));
        }
        for height in BTreeSet::from([anchor, common, tip]) {
            if self.budget.block(api, height).await?["hash"] != self.hashes[&height] {
                return Err(err("SNAPSHOT_REORGED"));
            }
        }
        Ok(())
    }
}

pub(super) async fn finality(
    api: &Api,
    witness: &Api,
    commitment: &Value,
    previous: Option<&(u64, String)>,
) -> Result<Value> {
    let anchor = quantity_u64(&commitment["anchorNumber"])?;
    let hash = &commitment["anchorHash"];
    let (mut left, mut right) = tokio::try_join!(
        Path::read(api, anchor, hash),
        Path::read(witness, anchor, hash)
    )?;
    let common = left.tip()?.min(right.tip()?);
    if left.hashes[&common] != right.hashes[&common] {
        return Err(err("EVM_NODE_RECEIPT_WITNESS_MISMATCH"));
    }
    if let Some((height, pinned)) = previous {
        if *height > common
            || left.hashes.get(height).and_then(Value::as_str) != Some(pinned.as_str())
        {
            return Err(err("RECEIPT_JOURNAL_CONFLICT"));
        }
    }
    tokio::try_join!(
        left.recheck(api, common, anchor),
        right.recheck(witness, common, anchor)
    )?;
    Ok(
        json!({"commonNumber":format!("0x{common:x}"),"commonHash":left.hashes[&common],
        "anchorNumber":commitment["anchorNumber"],"anchorHash":hash,"finalizedTagCoversAnchor":true}),
    )
}

/// Collect the unique contiguous header path from the start of the settled
/// window to its first settling header. Older C-Chain blocks settle themselves.
async fn window(
    api: &Api,
    budget: &mut Budget,
    headers: &mut BTreeMap<u64, Value>,
    height: u64,
) -> Result<(u64, u64, u64)> {
    if quantity_u64(&headers[&height]["timestamp"])? < HELICON {
        return Ok((height, height, height));
    }
    for ahead in 1..=32 {
        let anchor = height.checked_add(ahead).ok_or_else(|| err(LIMIT))?;
        let next = budget.block(api, anchor).await?;
        let end = settled(&next)?;
        let prev = &headers[&(anchor - 1)];
        let prior = settled(prev)?;
        if next["parentHash"] != prev["hash"] || end < prior {
            return Err(err(MISMATCH));
        }
        headers.insert(anchor, next);
        if end < height {
            continue;
        }
        let start = prior + 1;
        if end - start >= 16 {
            return Err(err(LIMIT));
        }
        for n in (start..height).rev() {
            let parent = budget.block(api, n).await?;
            let child = &headers[&(n + 1)];
            if child["parentHash"] != parent["hash"] || settled(&child)? < settled(&parent)? {
                return Err(err(MISMATCH));
            }
            headers.insert(n, parent);
        }
        return Ok((start, end, anchor));
    }
    Err(err(LIMIT))
}

fn add_bloom(bloom: &mut [u8; 256], payload: &ReceiptPayload) -> Result<()> {
    let mut computed = [0u8; 256];
    for log in &payload.logs {
        if log.topics.len() > 4 || payload.status == 0 {
            return Err(err(MISMATCH));
        }
        for key in
            std::iter::once(log.address.as_slice()).chain(log.topics.iter().map(|t| t.as_slice()))
        {
            let digest = keccak256(key);
            for pair in digest[..6].chunks_exact(2) {
                let bit = (usize::from(pair[0]) * 256 + usize::from(pair[1])) & 2047;
                computed[255 - bit / 8] |= 1 << (bit % 8);
            }
        }
    }
    if computed != payload.bloom {
        return Err(err(MISMATCH));
    }
    for (dest, src) in bloom.iter_mut().zip(computed) {
        *dest |= src;
    }
    Ok(())
}

pub(super) async fn prove(api: &Api, receipt: &Value) -> Result<Proof> {
    let height = quantity_u64(&receipt["blockNumber"])?;
    let mut budget = Budget(16 * 1024 * 1024);
    let block = budget.block(api, height).await?;
    if block["hash"] != receipt["blockHash"] {
        return Err(err("SNAPSHOT_REORGED"));
    }
    let mut headers = BTreeMap::from([(height, block)]);
    let (start, end, anchor) = window(api, &mut budget, &mut headers, height).await?;
    let mut all = Vec::new();
    let mut seen = BTreeSet::new();
    let mut bloom = [0u8; 256];
    let mut wire = None;
    let fork = if anchor == height {
        "coreth"
    } else {
        "coreth-sae"
    };
    for n in start..=end {
        let current = &headers[&n];
        let hashes = current["transactions"]
            .as_array()
            .ok_or_else(|| err(MISMATCH))?;
        if hashes.len() + all.len() > transactions::MAX_TRANSACTIONS {
            return Err(err(LIMIT));
        }
        let receipts = rpc(api, CHAIN, "eth_getBlockReceipts", json!([current["hash"]])).await?;
        budget.charge(
            serde_json::to_vec(&receipts)
                .map_err(|_| err(MISMATCH))?
                .len(),
        )?;
        let encoded = encode_receipts(current, hashes, &receipts, fork)?;
        let wires = transactions::verified_wires(api, CHAIN, current, hashes).await?;
        for (index, (raw, (kind, payload))) in wires.into_iter().zip(&encoded).enumerate() {
            budget.charge(raw.len())?;
            let actual = if raw[0] >= 0xc0 { 0 } else { raw[0] };
            if *kind != actual || raw[0] == 0 || !seen.insert(receipt_bytes::<32>(&hashes[index])?)
            {
                return Err(err(MISMATCH));
            }
            add_bloom(&mut bloom, payload)?;
            if n == height && hashes[index] == receipt["transactionHash"] {
                if receipts[index] != *receipt {
                    return Err(err(MISMATCH));
                }
                wire = Some(raw);
            }
        }
        all.extend(encoded);
    }
    let head = &headers[&anchor];
    verify_receipt_root(head, &all)?;
    if bloom != receipt_bytes::<256>(&head["logsBloom"])? {
        return Err(err(MISMATCH));
    }
    let commitment = json!({"kind":fork,"windowStart":format!("0x{start:x}"),"windowEnd":format!("0x{end:x}"),
        "anchorNumber":head["number"],"anchorHash":head["hash"],"receiptsRoot":head["receiptsRoot"]});
    Ok(Proof {
        state_root: head["stateRoot"].clone(),
        block: headers.remove(&height).ok_or_else(|| err(MISMATCH))?,
        wire: wire.ok_or_else(|| err(MISMATCH))?,
        commitment,
        anchor,
        budget,
    })
}

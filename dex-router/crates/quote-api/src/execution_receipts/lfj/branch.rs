//! One append replaces an entire local suffix. Rebuild the same active view
//! on restart, retaining the digest of displaced observations for conflict checks.
use super::{
    decimal, digest, hex_hash, Journal, LfjReplayJournal, Record, CONFLICT, CORRUPT, MAX_RECORDS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, hash, Amount, Result};
use xone_simulation::lfj_settlement::{reconcile_linked_block, Order};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::execution_receipts) struct Branch {
    schema_version: u32,
    revision: u64,
    blocks: Vec<Block>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Block {
    parent_hash: String,
    timestamp: u64,
    context_hash: String,
    boundaries: BTreeMap<String, [Amount; 2]>,
    record: Record,
}

impl Block {
    fn traded(&self) -> bool {
        self.record.reports.iter().any(|r| r.status == "SUCCEEDED")
    }
}

#[derive(Default)]
pub(in crate::execution_receipts) struct Chain {
    opening: BTreeMap<String, Amount>,
    active: BTreeMap<u64, Block>,
    revision: u64,
    reorganizations: u64,
}

impl Chain {
    pub(in crate::execution_receipts) fn len(&self) -> usize {
        self.active.len()
    }

    fn tip(&self) -> Option<Value> {
        self.active.last_key_value().map(|(_, block)| {
            json!({
                "revision":self.revision, "reorganizations":self.reorganizations,
                "tipNumber":block.record.block_number, "tipHash":block.record.block_hash
            })
        })
    }
}

fn conflict() -> xone_domain::Error {
    err(CONFLICT)
}

fn quantity(v: &Value) -> Result<u64> {
    let raw = v
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .ok_or_else(conflict)?;
    u64::from_str_radix(raw, 16).map_err(|_| conflict())
}

struct Change {
    start: u64,
    replacement: bool,
    digests: Vec<String>,
}

impl Journal {
    /// Validate the proposed replacement before touching the file or the
    /// active view. A replay of a matching prefix is not a request to truncate.
    fn check_branch(&self, branch: &Branch) -> Result<Option<Change>> {
        let chain = &self.lfj_chain;
        if !self.lfj_records.is_empty()
            || branch.schema_version != 5
            || chain.revision.checked_add(1) != Some(branch.revision)
        {
            return Err(conflict());
        }
        let head = branch.blocks.first().ok_or_else(conflict)?;
        let start = decimal(&head.record.block_number)?;
        let prefix = chain.active.range(..start);
        if self.record_count() - chain.len() + prefix.clone().count() + branch.blocks.len()
            > MAX_RECORDS
        {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        if let Some((base, root)) = chain.active.first_key_value() {
            if start < *base
                || (start == *base && root.parent_hash != head.parent_hash)
                || head.context_hash != root.context_hash
            {
                return Err(conflict());
            }
        }
        let mut prior = None;
        let mut hashes = BTreeSet::new();
        if let Some((_, root)) = chain.active.first_key_value() {
            hashes.insert(&root.parent_hash);
        }
        let mut transactions = BTreeSet::new();
        let mut slots = BTreeMap::new();
        let mut replacement = false;
        let mut changed = false;
        let mut digests = Vec::with_capacity(branch.blocks.len());
        let mut height = start;
        for (h, block) in prefix {
            prior = Some((*h, block));
            hashes.insert(&block.record.block_hash);
            transactions.extend(block.record.reports.iter().map(|r| &r.transaction_hash));
            slots.extend(block.boundaries.iter().map(|(slot, pair)| (slot, &pair[1])));
        }
        for (index, block) in branch.blocks.iter().enumerate() {
            let record = &block.record;
            if index != 0 {
                height = height.checked_add(1).ok_or_else(conflict)?;
            }
            if record.validate()? != height
                || record.revision != 1
                || record.reorganizations != 0
                || !hex_hash(&block.parent_hash)
                || !digest(&block.context_hash)
                || block.context_hash != head.context_hash
                || block.boundaries.is_empty()
                || !hashes.insert(&record.block_hash)
                || record
                    .reports
                    .iter()
                    .any(|r| !transactions.insert(&r.transaction_hash))
            {
                return Err(conflict());
            }
            if let Some((parent_height, parent)) = prior {
                if parent_height.checked_add(1) != Some(height)
                    || block.parent_hash != parent.record.block_hash
                    || block.timestamp < parent.timestamp
                {
                    return Err(conflict());
                }
            } else if block.parent_hash == record.block_hash {
                return Err(conflict());
            } else {
                hashes.insert(&block.parent_hash);
            }
            for (slot, [before, after]) in &block.boundaries {
                let prior_value = slots
                    .insert(slot, after)
                    .or_else(|| chain.opening.get(slot));
                if !digest(slot) || prior_value.is_some_and(|prev| prev != before) {
                    return Err(conflict());
                }
            }
            let fingerprint = hash(&("lfj-linked/1", block))?;
            if self
                .lfj_blocks
                .get(&record.block_hash)
                .is_some_and(|prior| *prior != fingerprint)
            {
                return Err(conflict());
            }
            digests.push(fingerprint);
            if let Some(old) = chain.active.get(&height) {
                replacement |= old.record.block_hash != record.block_hash;
            } else {
                changed = true;
            }
            prior = Some((height, block));
        }
        Ok((changed || replacement).then_some(Change {
            start,
            replacement,
            digests,
        }))
    }

    fn install_branch(&mut self, branch: Branch, change: Change) {
        let chain = &mut self.lfj_chain;
        drop(chain.active.split_off(&change.start));
        for ((index, block), fingerprint) in
            branch.blocks.into_iter().enumerate().zip(change.digests)
        {
            // check_branch already verified every consecutive height and its range.
            let height = change.start + index as u64;
            for (slot, [before, _]) in &block.boundaries {
                chain
                    .opening
                    .entry(slot.clone())
                    .or_insert_with(|| before.clone());
            }
            self.lfj_blocks
                .insert(block.record.block_hash.clone(), fingerprint);
            chain.active.insert(height, block);
        }
        chain.revision = branch.revision;
        chain.reorganizations += u64::from(change.replacement);
    }

    pub(in crate::execution_receipts) fn restore_lfj_branch(
        &mut self,
        branch: Branch,
    ) -> Result<()> {
        let change = self
            .check_branch(&branch)
            .map_err(|_| err(CORRUPT))?
            .ok_or_else(|| err(CORRUPT))?;
        self.install_branch(branch, change);
        Ok(())
    }
}

impl LfjReplayJournal {
    fn chain(&self) -> Result<&Chain> {
        if !self.0.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        if !self.0.lfj_records.is_empty() {
            return Err(conflict());
        }
        Ok(&self.0.lfj_chain)
    }

    pub fn branch_tip(&self) -> Result<Option<Value>> {
        Ok(self.chain()?.tip())
    }

    pub fn load_branch(&self, height: u64) -> Result<Option<Value>> {
        Ok(self.chain()?.active.get(&height).map(|block| {
            json!({
                "blockNumber":block.record.block_number, "blockHash":block.record.block_hash,
                "parentHash":block.parent_hash, "reports":block.record.reports
            })
        }))
    }

    /// Append or replace contiguous nonempty local blocks against a single
    /// chain revision. Genesis for this replay is the caller's first parent.
    pub fn record_branch(
        &mut self,
        blocks: &[(&[Order<'_>], &Value)],
        expected_revision: u64,
    ) -> Result<Value> {
        let chain = self.chain()?;
        if chain.revision != expected_revision || !(1..=MAX_RECORDS).contains(&blocks.len()) {
            return Err(conflict());
        }
        let start = quantity(&blocks[0].1["block"]["number"])?;
        let mut traded = chain.active.range(..start).any(|(_, b)| b.traded());
        let mut branch = Branch {
            schema_version: 5,
            revision: expected_revision.checked_add(1).ok_or_else(conflict)?,
            blocks: Vec::with_capacity(blocks.len()),
        };
        for &(orders, obs) in blocks {
            let header = &obs["block"];
            let binding = orders.first().ok_or_else(conflict)?.binding;
            let result = reconcile_linked_block(orders, obs, traded)?;
            let block = Block {
                parent_hash: header["parentHash"]
                    .as_str()
                    .ok_or_else(conflict)?
                    .to_owned(),
                timestamp: quantity(&header["timestamp"])?,
                context_hash: hash(&(
                    "lfj-context/1",
                    &binding["executor"],
                    &binding["pool_state_hashes"],
                ))?,
                boundaries: result.boundaries,
                record: Record::from_reports(quantity(&header["number"])?, result.reports, 0)?,
            };
            traded |= block.traded();
            branch.blocks.push(block);
        }
        if let Some(change) = self.0.check_branch(&branch)? {
            self.0.append(&branch)?;
            self.0.install_branch(branch, change);
        }
        self.0.lfj_chain.tip().ok_or_else(conflict)
    }
}

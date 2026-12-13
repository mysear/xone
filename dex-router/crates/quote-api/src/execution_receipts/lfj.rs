//! Atomic summaries for controlled local LFJ forks. Keep independent height
//! records and linked local branches separate. Neither proves finality.
use super::{Journal, MAX_RECORDS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::Path};
use xone_domain::{err, hash, Amount, Result};
use xone_simulation::lfj_settlement::{reconcile_block, Order, MAX_BLOCK_ORDERS};

mod branch;
pub(super) use branch::{Branch, Chain};

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

/// A replay-only view of the shared receipt file. No submission capability.
pub struct LfjReplayJournal(Journal);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Record {
    schema_version: u32,
    revision: u64,
    reorganizations: u64,
    block_hash: String,
    block_number: String,
    reports: Vec<Report>,
}

// Whitelist every persisted field. Neither the order nor the raw VM
// observation (which may include transaction data) goes into the log.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Report {
    scope: String,
    finalized: bool,
    binding_hash: String,
    transaction_hash: String,
    block_hash: String,
    observation_hash: String,
    status: String,
    spent: Amount,
    received: Amount,
    gas_used: String,
    native_fee: Amount,
    effective_gas_price: Amount,
    transaction_index: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_amount"
    )]
    intermediate_delivered: Option<Amount>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_amount"
    )]
    intermediate_spent: Option<Amount>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_amount"
    )]
    intermediate_surplus: Option<Amount>,
}

// Old single-pair entries omit these fields. Explicit null is not an amount.
fn present_amount<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Amount>, D::Error> {
    Amount::deserialize(d).map(Some)
}

impl Report {
    fn validate_route(&self, version: u32) -> Result<()> {
        match (
            version,
            self.scope.as_str(),
            &self.intermediate_delivered,
            &self.intermediate_spent,
            &self.intermediate_surplus,
        ) {
            (3, "LOCAL_LFJ_BLOCK", None, None, None) => Ok(()),
            (4, "LOCAL_LFJ_V3_BLOCK", Some(delivered), Some(spent), Some(surplus))
                if delivered.0.bits() <= 128
                    && delivered.0 == &spent.0 + &surplus.0
                    && match self.status.as_str() {
                        "SUCCEEDED" => spent != &Amount::zero(),
                        "REVERTED" => delivered == &Amount::zero(),
                        _ => false,
                    } =>
            {
                Ok(())
            }
            _ => Err(err(CORRUPT)),
        }
    }
}

pub(super) fn digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

pub(super) fn hex_hash(value: &str) -> bool {
    value
        .strip_prefix("0x")
        .is_some_and(|v| digest(v) && v.bytes().any(|b| b != b'0'))
}

pub(super) fn decimal(value: &str) -> Result<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|n| n.to_string() == value)
        .ok_or_else(|| err(CORRUPT))
}

impl Record {
    fn from_reports(height: u64, reports: Vec<Value>, reorganizations: u64) -> Result<Self> {
        let first = reports.first().ok_or_else(|| err(CORRUPT))?;
        let record = Self {
            schema_version: if first["scope"] == "LOCAL_LFJ_V3_BLOCK" {
                4
            } else {
                3
            },
            revision: reorganizations
                .checked_add(1)
                .ok_or_else(|| err(CONFLICT))?,
            reorganizations,
            block_hash: first["blockHash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .to_owned(),
            block_number: height.to_string(),
            reports: reports
                .into_iter()
                .map(serde_json::from_value)
                .collect::<serde_json::Result<_>>()
                .map_err(|_| err(CORRUPT))?,
        };
        record.validate()?;
        Ok(record)
    }

    fn public(&self) -> Value {
        json!({"revision":self.revision,"reorganizations":self.reorganizations,
            "blockHash":self.block_hash,"blockNumber":self.block_number,"reports":self.reports})
    }

    fn validate(&self) -> Result<u64> {
        let height = decimal(&self.block_number)?;
        if height == 0
            || !hex_hash(&self.block_hash)
            || !(1..=MAX_BLOCK_ORDERS).contains(&self.reports.len())
        {
            return Err(err(CORRUPT));
        }
        let mut seen = BTreeSet::new();
        let mut total_gas = 0u64;
        for (i, r) in self.reports.iter().enumerate() {
            r.validate_route(self.schema_version)?;
            let gas = decimal(&r.gas_used)?;
            total_gas = total_gas.checked_add(gas).ok_or_else(|| err(CORRUPT))?;
            if r.finalized
                || r.block_hash != self.block_hash
                || r.transaction_index != i.to_string()
                || !hex_hash(&r.transaction_hash)
                || !seen.insert(&r.transaction_hash)
                || !digest(&r.binding_hash)
                || !digest(&r.observation_hash)
                || r.observation_hash != self.reports[0].observation_hash
                || gas < 21_000
                || r.native_fee.0 != &r.effective_gas_price.0 * gas
            {
                return Err(err(CORRUPT));
            }
            match r.status.as_str() {
                "SUCCEEDED"
                    if [&r.spent, &r.received]
                        .iter()
                        .all(|v| (1..=128).contains(&v.0.bits())) => {}
                "REVERTED" if r.spent == Amount::zero() && r.received == Amount::zero() => {}
                _ => return Err(err(CORRUPT)),
            }
        }
        Ok(height)
    }
}

impl Journal {
    // Remember the digest even after replacement. Returning to a previous
    // fork is valid only if the block's height and entire summary agree.
    fn lfj_digest(&self, record: &Record) -> Result<String> {
        let digest = hash(&("lfj-replay/1", &record.block_number, &record.reports))?;
        if self
            .lfj_blocks
            .get(&record.block_hash)
            .is_some_and(|v| *v != digest)
        {
            return Err(err(CONFLICT));
        }
        Ok(digest)
    }

    fn install_lfj(&mut self, height: u64, record: Record, digest: String) {
        self.lfj_blocks.insert(record.block_hash.clone(), digest);
        self.lfj_records.insert(height, record);
    }

    pub(super) fn restore_lfj(&mut self, record: Record) -> Result<()> {
        if self.lfj_chain.len() != 0 {
            return Err(err(CORRUPT));
        }
        let height = record.validate()?;
        let old = self.lfj_records.get(&height);
        if old.is_some_and(|r| r.block_hash == record.block_hash)
            || record.reorganizations != old.map_or(0, |r| r.revision)
            || record.reorganizations.checked_add(1) != Some(record.revision)
        {
            return Err(err(CORRUPT));
        }
        let digest = self.lfj_digest(&record).map_err(|_| err(CORRUPT))?;
        self.install_lfj(height, record, digest);
        Ok(())
    }
}

impl LfjReplayJournal {
    pub fn open(path: &Path) -> Result<Self> {
        Journal::open(path, 1).map(Self)
    }

    pub fn load(&self, height: u64) -> Result<Option<Value>> {
        if !self.0.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        Ok(self.0.lfj_records.get(&height).map(Record::public))
    }

    /// Recompute all reports before checking the compare-and-swap revision.
    /// Each changed block occupies one fsynced entry, never a prefix of rows.
    pub fn record(
        &mut self,
        orders: &[Order<'_>],
        observation: &Value,
        expected_revision: u64,
    ) -> Result<Value> {
        if !self.0.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        if self.0.lfj_chain.len() != 0 {
            return Err(err(CONFLICT));
        }
        let reports = reconcile_block(orders, observation)?;
        let block = &observation["block"];
        let number = block["number"]
            .as_str()
            .and_then(|n| n.strip_prefix("0x"))
            .ok_or_else(|| err(CORRUPT))?;
        let height = u64::from_str_radix(number, 16).map_err(|_| err(CORRUPT))?;
        let old = self.0.lfj_records.get(&height);
        if old.map_or(0, |r| r.revision) != expected_revision {
            return Err(err(CONFLICT));
        }
        if old.is_none() && self.0.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        let record = Record::from_reports(height, reports, expected_revision)?;
        let digest = self.0.lfj_digest(&record)?;
        if let Some(previous) = old.filter(|r| r.block_hash == record.block_hash) {
            return Ok(previous.public());
        }
        let summary = record.public();
        self.0.append(&record)?;
        self.0.install_lfj(height, record, digest);
        Ok(summary)
    }
}

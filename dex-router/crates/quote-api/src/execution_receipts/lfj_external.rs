//! External LFJ observations are distinct from the local replay chain.
//! Store the validated unsigned binding and settlement, never RPC bodies,
//! signed envelopes, credentials or raw account snapshots.
use super::{
    lfj::{decimal, digest, hex_hash},
    Journal, MAX_RECORDS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::{err, hash, Amount, Result};
use xone_simulation::lfj_settlement::validate_receipt_binding;

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    schema_version: u32,
    pub revision: u64,
    pub reorganizations: u64,
    pub check_balances: bool,
    pub check_witness: bool,
    pub binding: Value,
    pub genesis_hash: String,
    transaction_hash: String,
    inclusion: Option<Inclusion>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Inclusion {
    block_hash: String,
    anchor_hash: String,
    commitment_hash: String,
    balances_hash: Option<String>,
    settlement: Settlement,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Settlement {
    status: String,
    spent: Amount,
    received: Amount,
    intermediate_delivered: Amount,
    intermediate_spent: Amount,
    intermediate_surplus: Amount,
    nonce: String,
    gas_used: String,
    effective_gas_price: Amount,
    native_fee: Amount,
}

pub(super) struct History {
    latest: Record,
    // Retain evidence even when a transaction temporarily disappears.
    blocks: BTreeMap<String, (Settlement, Option<String>)>,
    anchors: BTreeMap<String, String>,
}

impl Inclusion {
    fn from_result(result: &Value) -> Result<Option<Self>> {
        if result["status"] == "NOT_OBSERVED" {
            return Ok(None);
        }
        let commitment = &result["receiptCommitment"];
        let mut settlement = result["settlement"].clone();
        let balances = settlement
            .as_object_mut()
            .ok_or_else(|| err(CORRUPT))?
            .remove("balances");
        Ok(Some(Self {
            block_hash: result["blockHash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .into(),
            anchor_hash: commitment["anchorHash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .into(),
            commitment_hash: hash(&(
                commitment,
                &result["blockHash"],
                &result["blockNumber"],
                &result["transactionIndex"],
            ))?,
            balances_hash: balances.as_ref().map(hash).transpose()?,
            settlement: serde_json::from_value(settlement).map_err(|_| err(CORRUPT))?,
        }))
    }

    fn validate(&self, record: &Record) -> Result<()> {
        let s = &self.settlement;
        let binding = &record.binding;
        let gas = decimal(&s.gas_used)?;
        if !hex_hash(&self.block_hash)
            || !hex_hash(&self.anchor_hash)
            || !digest(&self.commitment_hash)
            || self.balances_hash.is_some() != record.check_balances
            || self.balances_hash.as_deref().is_some_and(|v| !digest(v))
            || decimal(&s.nonce)? == u64::MAX
            || gas < 21_000
            || s.native_fee.0 != &s.effective_gas_price.0 * gas
            || s.intermediate_delivered.0 != &s.intermediate_spent.0 + &s.intermediate_surplus.0
        {
            return Err(err(CORRUPT));
        }
        match s.status.as_str() {
            "SUCCESS" => {
                let amount = |name: &str| -> Result<Amount> {
                    binding[name]
                        .as_str()
                        .ok_or_else(|| err(CORRUPT))?
                        .parse()
                        .map_err(|_| err(CORRUPT))
                };
                if s.spent != amount("max_input")? || s.received < amount("min_output")? {
                    return Err(err(CORRUPT));
                }
                if binding.get("lfj_first").is_some() {
                    if s.intermediate_spent == Amount::zero()
                        || s.intermediate_surplus != amount("intermediate_surplus")?
                        || (binding["transaction"]["data"]
                            .as_str()
                            .is_some_and(|v| v.len() == 2 + 2 * (4 + 9 * 32))
                            && (s.received != amount("expected_output")?
                                || s.intermediate_spent != amount("mid_input")?))
                    {
                        return Err(err(CORRUPT));
                    }
                } else if s.intermediate_delivered != Amount::zero() {
                    return Err(err(CORRUPT));
                }
            }
            "REVERTED"
                if s.spent == Amount::zero()
                    && s.received == Amount::zero()
                    && s.intermediate_delivered == Amount::zero() => {}
            _ => return Err(err(CORRUPT)),
        }
        Ok(())
    }
}

impl Record {
    fn key(&self) -> Result<(String, String)> {
        if self.schema_version != 6
            || !hex_hash(&self.genesis_hash)
            || !hex_hash(&self.transaction_hash)
        {
            return Err(err(CORRUPT));
        }
        validate_receipt_binding(&self.binding).map_err(|_| err(CORRUPT))?;
        if let Some(inclusion) = &self.inclusion {
            inclusion.validate(self)?;
        }
        Ok((
            self.transaction_hash.clone(),
            self.binding["binding_hash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .into(),
        ))
    }

    fn next(&self, history: Option<&History>) -> Result<(u64, u64)> {
        let Some(history) = history else {
            return Ok((1, 0));
        };
        let old = &history.latest;
        if self.binding != old.binding
            || self.genesis_hash != old.genesis_hash
            || (old.check_balances && !self.check_balances)
            || (old.check_witness && !self.check_witness)
        {
            return Err(err(CONFLICT));
        }
        if let Some(info) = &self.inclusion {
            if let Some((checkpoint, balances)) = history.blocks.get(&info.block_hash) {
                if checkpoint != &info.settlement
                    || (balances.is_some() && balances != &info.balances_hash)
                {
                    return Err(err(CONFLICT));
                }
            }
            if history
                .anchors
                .get(&info.anchor_hash)
                .is_some_and(|h| h != &info.commitment_hash)
            {
                return Err(err(CONFLICT));
            }
        }
        if self.inclusion == old.inclusion
            && old.check_balances == self.check_balances
            && old.check_witness == self.check_witness
        {
            return Ok((old.revision, old.reorganizations));
        }
        // With delayed settlement, a replacement can affect just the
        // successor anchor while the original execution block survives.
        let lost = old.inclusion.as_ref().is_some_and(|before| {
            self.inclusion.as_ref().is_none_or(|after| {
                before.block_hash != after.block_hash || before.anchor_hash != after.anchor_hash
            })
        });
        Ok((old.revision + 1, old.reorganizations + u64::from(lost)))
    }
}

impl Journal {
    fn install_external(&mut self, key: (String, String), record: Record) {
        let history = self.lfj_external.entry(key).or_insert_with(|| History {
            latest: record.clone(),
            blocks: BTreeMap::new(),
            anchors: BTreeMap::new(),
        });
        if let Some(info) = &record.inclusion {
            history.blocks.insert(
                info.block_hash.clone(),
                (info.settlement.clone(), info.balances_hash.clone()),
            );
            history
                .anchors
                .insert(info.anchor_hash.clone(), info.commitment_hash.clone());
        }
        history.latest = record;
    }

    pub(super) fn restore_lfj_external(&mut self, record: Record) -> Result<()> {
        let key = record.key()?;
        let history = self.lfj_external.get(&key);
        if history.is_some_and(|h| h.latest.revision == record.revision)
            || (record.revision, record.reorganizations)
                != record.next(history).map_err(|_| err(CORRUPT))?
        {
            return Err(err(CORRUPT));
        }
        self.install_external(key, record);
        Ok(())
    }

    pub(crate) fn lfj_external_load(&self, tx: &str, binding: &str) -> Result<Option<Record>> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        Ok(self
            .lfj_external
            .get(&(tx.into(), binding.into()))
            .map(|h| h.latest.clone()))
    }

    pub(crate) fn lfj_external_record(
        &mut self,
        binding: &Value,
        result: &Value,
        check_balances: bool,
        expected_revision: u64,
    ) -> Result<Record> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        let mut record = Record {
            schema_version: 6,
            revision: 0,
            reorganizations: 0,
            binding: binding.clone(),
            check_balances,
            check_witness: result.get("witness").is_some(),
            transaction_hash: result["transactionHash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .into(),
            genesis_hash: result["genesisHash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?
                .into(),
            inclusion: Inclusion::from_result(result)?,
        };
        let key = record.key()?;
        let history = self.lfj_external.get(&key);
        if history.map_or(0, |h| h.latest.revision) != expected_revision {
            return Err(err(CONFLICT));
        }
        if history.is_none() && self.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        (record.revision, record.reorganizations) = record.next(history)?;
        if record.revision != expected_revision {
            self.append(&record)?;
            self.install_external(key, record.clone());
        }
        Ok(record)
    }
}

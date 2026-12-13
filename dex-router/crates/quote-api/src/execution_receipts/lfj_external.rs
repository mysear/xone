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

fn disabled(value: &bool) -> bool {
    !value
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    schema_version: u32,
    pub revision: u64,
    pub reorganizations: u64,
    pub check_balances: bool,
    pub check_witness: bool,
    // Omit inactive extensions to preserve schema 6 through 9 entry hashes.
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_state_proof: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_token_proof: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_pending: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_allowance: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finality: Option<(u64, String)>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    allowance_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state_proof_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token_proof_hash: Option<String>,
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
    pub(super) latest: Record,
    // Retain evidence even when a transaction temporarily disappears.
    pending_hash: Option<String>,
    blocks: BTreeMap<String, BlockEvidence>,
    anchors: BTreeMap<String, AnchorEvidence>,
}

struct BlockEvidence {
    settlement: Settlement,
    balances: Option<String>,
    allowance: Option<String>,
}

struct AnchorEvidence {
    commitment: String,
    state: Option<String>,
    tokens: Option<String>,
}

impl Inclusion {
    fn from_result(binding: &Value, result: &Value) -> Result<Option<Self>> {
        if result["status"] == "NOT_OBSERVED" || result["status"] == "PENDING" {
            return Ok(None);
        }
        let commitment = &result["receiptCommitment"];
        let mut settlement = result["settlement"].clone();
        let mut balances = settlement
            .as_object_mut()
            .ok_or_else(|| err(CORRUPT))?
            .remove("balances");
        // A same-block upgrade must preserve the old balance and token proof
        // digests. The proven allowance is the very same post-state word
        // bound by the separate execution-block allowance digest.
        let take = |value: &mut Option<Value>| value.as_mut()?.as_object_mut()?.remove("allowance");
        let allowance = take(&mut balances);
        let mut token_proof = result.get("tokenProof").cloned();
        let proved = take(&mut token_proof);
        let settlement: Settlement =
            serde_json::from_value(settlement).map_err(|_| err(CORRUPT))?;
        if let Some(a) = &allowance {
            let bad = || err(CORRUPT);
            let before: Amount = a["before"]
                .as_str()
                .ok_or_else(bad)?
                .parse()
                .map_err(|_| bad())?;
            let after: Amount = a["after"]
                .as_str()
                .ok_or_else(bad)?
                .parse()
                .map_err(|_| bad())?;
            let behavior = crate::evm_receipt::allowance_behavior(
                &before,
                &after,
                &settlement.spent,
                settlement.status == "REVERTED",
            )
            .map_err(|_| bad())?;
            let bound = &binding["allowance"];
            let expected = serde_json::json!({"token":bound["token"], "owner":bound["owner"],
                "spender":bound["spender"], "after":after});
            if a.as_object().map(|m| m.len()) != Some(6)
                || ["token", "owner", "spender"]
                    .iter()
                    .any(|k| a[*k] != bound[*k])
                || a["behavior"] != behavior
                || (token_proof.is_some() && proved.as_ref() != Some(&expected))
            {
                return Err(bad());
            }
        } else if proved.is_some() {
            return Err(err(CORRUPT));
        }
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
            allowance_hash: allowance.as_ref().map(hash).transpose()?,
            state_proof_hash: result.get("stateProof").map(hash).transpose()?,
            token_proof_hash: token_proof.as_ref().map(hash).transpose()?,
            settlement,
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
            || self.allowance_hash.is_some() != record.check_allowance
            || self.allowance_hash.as_deref().is_some_and(|v| !digest(v))
            || self.state_proof_hash.is_some() != record.check_state_proof
            || self.state_proof_hash.as_deref().is_some_and(|v| !digest(v))
            || self.token_proof_hash.is_some() != record.check_token_proof
            || self.token_proof_hash.as_deref().is_some_and(|v| !digest(v))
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
    pub(super) fn status(&self) -> &str {
        if let Some(inclusion) = &self.inclusion {
            &inclusion.settlement.status
        } else if self.pending_hash.is_some() {
            "PENDING"
        } else {
            "NOT_OBSERVED"
        }
    }

    fn schema(state: bool, tokens: bool, finality: bool, pending: bool, allowance: bool) -> u32 {
        if allowance {
            17
        } else if pending {
            9
        } else if tokens {
            8
        } else if state || finality {
            7
        } else {
            6
        }
    }

    fn key(&self) -> Result<(String, String)> {
        if self.schema_version
            != Self::schema(
                self.check_state_proof,
                self.check_token_proof,
                self.finality.is_some(),
                self.check_pending,
                self.check_allowance,
            )
            || ((self.check_state_proof || self.finality.is_some()) && self.inclusion.is_none())
            || self
                .pending_hash
                .as_deref()
                .is_some_and(|h| !self.check_pending || self.inclusion.is_some() || !digest(h))
            || (self.check_token_proof && !self.check_state_proof)
            || ((self.check_state_proof || self.check_allowance) && !self.check_balances)
            || self
                .finality
                .as_ref()
                .is_some_and(|(n, h)| !self.check_witness || *n == 0 || !hex_hash(h))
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
            || (old.check_allowance && !self.check_allowance)
            || (old.check_witness && !self.check_witness)
            || (old.check_state_proof && !self.check_state_proof)
            || (old.check_token_proof && !self.check_token_proof)
            || (old.check_pending && !self.check_pending)
            || matches!((&history.pending_hash, &self.pending_hash), (Some(a), Some(b)) if a != b)
            || (old.finality.is_some()
                && (old.finality != self.finality
                    || old.inclusion.as_ref().map(|i| &i.anchor_hash)
                        != self.inclusion.as_ref().map(|i| &i.anchor_hash)))
        {
            return Err(err(CONFLICT));
        }
        if let Some(info) = &self.inclusion {
            if let Some(block) = history.blocks.get(&info.block_hash) {
                if block.settlement != info.settlement
                    || (block.balances.is_some() && block.balances != info.balances_hash)
                    || (block.allowance.is_some() && block.allowance != info.allowance_hash)
                {
                    return Err(err(CONFLICT));
                }
            }
            if history
                .anchors
                .get(&info.anchor_hash)
                .is_some_and(|anchor| {
                    anchor.commitment != info.commitment_hash
                        || (anchor.state.is_some() && anchor.state != info.state_proof_hash)
                        || (anchor.tokens.is_some() && anchor.tokens != info.token_proof_hash)
                })
            {
                return Err(err(CONFLICT));
            }
        }
        if self.inclusion == old.inclusion
            && self.pending_hash == old.pending_hash
            && self.check_pending == old.check_pending
            && old.check_balances == self.check_balances
            && old.check_allowance == self.check_allowance
            && old.check_witness == self.check_witness
            && old.finality == self.finality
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
            pending_hash: None,
            blocks: BTreeMap::new(),
            anchors: BTreeMap::new(),
        });
        if let Some(digest) = &record.pending_hash {
            history.pending_hash = Some(digest.clone());
        }
        if let Some(info) = &record.inclusion {
            history.blocks.insert(
                info.block_hash.clone(),
                BlockEvidence {
                    settlement: info.settlement.clone(),
                    balances: info.balances_hash.clone(),
                    allowance: info.allowance_hash.clone(),
                },
            );
            history.anchors.insert(
                info.anchor_hash.clone(),
                AnchorEvidence {
                    commitment: info.commitment_hash.clone(),
                    state: info.state_proof_hash.clone(),
                    tokens: info.token_proof_hash.clone(),
                },
            );
        }
        history.latest = record;
    }

    pub(super) fn restore_lfj_external(&mut self, record: Record) -> Result<()> {
        let key = record.key()?;
        let registered = self
            .matches_build("evm:43114", &key.0, &record.genesis_hash, &record.binding)
            .map_err(|_| err(CORRUPT))?;
        let history = self.lfj_external.get(&key);
        if history.is_some_and(|h| h.latest.revision == record.revision)
            || (record.revision, record.reorganizations)
                != record.next(history).map_err(|_| err(CORRUPT))?
        {
            return Err(err(CORRUPT));
        }
        if history.is_none() && registered {
            self.unobserved_builds -= 1;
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

    #[cfg(test)]
    pub(crate) fn lfj_external_record(
        &mut self,
        binding: &Value,
        result: &Value,
        check_balances: bool,
        expected_revision: u64,
    ) -> Result<Record> {
        self.lfj_external_record_with_allowance(
            binding,
            result,
            check_balances,
            false,
            expected_revision,
        )
    }

    pub(crate) fn lfj_external_record_with_allowance(
        &mut self,
        binding: &Value,
        result: &Value,
        check_balances: bool,
        check_allowance: bool,
        expected_revision: u64,
    ) -> Result<Record> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        let check_state_proof = result.get("stateProof").is_some();
        let check_token_proof = result.get("tokenProof").is_some();
        // The opt-in field is null while absent or mined. Its presence
        // preserves the lookup requirement if an inclusion later disappears.
        let check_pending = result.get("pending").is_some();
        let pending_hash = match (&result["pending"], result["status"] == "PENDING") {
            (Value::Null, false) => None,
            (summary @ Value::Object(_), true) => Some(hash(summary)?),
            _ => return Err(err(CORRUPT)),
        };
        let mut finality = None;
        if let Some(value) = result.get("finality") {
            let n = value["commonNumber"]
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .and_then(|s| u64::from_str_radix(s, 16).ok())
                .ok_or_else(|| err(CORRUPT))?;
            let h = value["commonHash"].as_str().ok_or_else(|| err(CORRUPT))?;
            if value["finalizedTagCoversAnchor"] != true
                || value["anchorHash"] != result["receiptCommitment"]["anchorHash"]
            {
                return Err(err(CORRUPT));
            }
            finality = Some((n, h.to_owned()));
        }
        let mut record = Record {
            schema_version: Record::schema(
                check_state_proof,
                check_token_proof,
                finality.is_some(),
                check_pending,
                check_allowance,
            ),
            check_state_proof,
            check_token_proof,
            check_pending,
            check_allowance,
            pending_hash,
            finality,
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
            inclusion: Inclusion::from_result(binding, result)?,
        };
        let key = record.key()?;
        let registered =
            self.matches_build("evm:43114", &key.0, &record.genesis_hash, &record.binding)?;
        let history = self.lfj_external.get(&key);
        if history.map_or(0, |h| h.latest.revision) != expected_revision {
            return Err(err(CONFLICT));
        }
        // The RPC verifier checked that the previous checkpoint is still
        // on both paths. Normal tip progress alone is not a new settlement.
        if let Some(old) = history.and_then(|h| h.latest.finality.as_ref()) {
            if record
                .finality
                .as_ref()
                .is_none_or(|new| new.0 < old.0 || (new.0 == old.0 && new.1 != old.1))
            {
                return Err(err(CONFLICT));
            }
            record.finality = Some(old.clone());
        }
        let first = history.is_none();
        if first && !registered && self.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        (record.revision, record.reorganizations) = record.next(history)?;
        if record.revision != expected_revision {
            self.append(&record)?;
            if first && registered {
                self.unobserved_builds -= 1;
            }
            self.install_external(key, record.clone());
        }
        Ok(record)
    }
}

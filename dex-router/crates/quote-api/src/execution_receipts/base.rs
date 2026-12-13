//! A Base observation can disappear or move. Never treat a stored success as final.
use super::{lfj::digest, Journal, MAX_RECORDS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use xone_domain::{err, hash, Result};

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

fn disabled(value: &bool) -> bool {
    !value
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BaseRecord {
    schema_version: u32,
    pub revision: u64,
    pub reorganizations: u64,
    pub check_balances: bool,
    // Preserve the exact serialized form and entry hash of versions 2 and 10.
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_pool_balances: bool,
    #[serde(default, skip_serializing_if = "disabled")]
    pub check_pending: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_hash: Option<String>,
    pub binding: Value,
    pub observation: Value,
}

fn block_hash(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| {
            s.len() == 66
                && s.starts_with("0x")
                && s[2..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .ok_or_else(|| err(CORRUPT))
}

fn height(value: &Value) -> Result<u64> {
    let raw = value
        .as_str()
        .and_then(|s| s.strip_prefix("0x"))
        .ok_or_else(|| err(CORRUPT))?;
    let n = u64::from_str_radix(raw, 16).map_err(|_| err(CORRUPT))?;
    if n == 0 || raw != format!("{n:x}") {
        return Err(err(CORRUPT));
    }
    Ok(n)
}

impl BaseRecord {
    fn schema(check_pending: bool, check_pool_balances: bool, finality: bool) -> u32 {
        if finality {
            return 14;
        }
        match (check_pending, check_pool_balances) {
            (false, false) => 2,
            (true, false) => 10,
            (false, true) => 12,
            (true, true) => 13,
        }
    }

    fn key(&self) -> Result<(String, String)> {
        let obs = &self.observation;
        let tx = block_hash(&obs["transactionHash"])?;
        block_hash(&obs["genesisHash"])?;
        let mut binding = self.binding.clone();
        let binding_digest = binding
            .as_object_mut()
            .and_then(|map| map.insert("binding_hash".into(), "".into()))
            .ok_or_else(|| err(CORRUPT))?;
        let expected = hash(&("base-v3-split/1", &binding))?;
        if let Some(witness) = obs.get("witness") {
            let covered = witness["finalizedTagCoversReceipt"]
                .as_bool()
                .ok_or_else(|| err(CORRUPT))?;
            if !self.check_balances
                || (covered && obs["blockHash"].is_null())
                || witness
                    != &serde_json::json!({"sources":2, "matched":true, "finalizedTagCoversReceipt":covered})
            {
                return Err(err(CORRUPT));
            }
        }
        let finality = obs.get("finality");
        if let Some(anchor) = finality {
            let included = height(&obs["blockNumber"])?;
            let head = height(&anchor["blockNumber"])?;
            let hash = block_hash(&anchor["blockHash"])?;
            if obs["witness"]["finalizedTagCoversReceipt"] != true
                || anchor["finalizedTagCoversReceipt"] != true
                || !anchor.as_object().is_some_and(|obj| obj.len() == 3)
                || head < included
                || head - included > 64
                || (head == included) != (hash == block_hash(&obs["blockHash"])?)
            {
                return Err(err(CORRUPT));
            }
        }
        if self.schema_version
            != Self::schema(
                self.check_pending,
                self.check_pool_balances,
                finality.is_some(),
            )
            || (self.check_pool_balances && !self.check_balances)
            || obs.get("pending").is_some()
            || self
                .pending_hash
                .as_deref()
                .is_some_and(|h| !self.check_pending || !digest(h))
            || (obs["status"] == "PENDING" && self.pending_hash.is_none())
            || obs.get("witnessCheckpoint").is_some()
            || binding_digest != expected
            || obs["bindingHash"] != expected
            || binding["transaction"]["chain_key"] != "evm:8453"
            || obs["chainKey"] != "evm:8453"
            || obs["authority"] != "NODE_OBSERVATION"
            || obs["bindingSource"] != "CALLER_SUPPLIED"
            || [
                "finalized",
                "submitted",
                "broadcast",
                "verified",
                "quoteVerified",
            ]
            .iter()
            .any(|name| obs[*name] != false)
        {
            return Err(err(CORRUPT));
        }
        match obs["status"].as_str() {
            Some("NOT_OBSERVED" | "PENDING")
                if ["blockHash", "blockNumber", "transactionIndex", "settlement"]
                    .iter()
                    .all(|name| obs.get(*name) == Some(&Value::Null)) => {}
            Some("SUCCESS" | "REVERTED")
                if obs["settlement"]["status"] == obs["status"]
                    && obs["blockNumber"].is_string()
                    && obs["transactionIndex"].is_string()
                    && matches!(
                        (self.check_balances, obs["settlement"].get("balances")),
                        (true, Some(Value::Object(_))) | (false, None)
                    )
                    && matches!(
                        (
                            self.check_pool_balances,
                            obs["settlement"]["balances"].get("poolAudit")
                        ),
                        (true, Some(Value::Object(_))) | (false, None)
                    ) =>
            {
                block_hash(&obs["blockHash"])?;
            }
            _ => return Err(err(CORRUPT)),
        }
        Ok((tx.to_owned(), expected))
    }

    // A refresh of the same canonical block may add balance or witness evidence but
    // cannot change the receipt. A missing block or direct replacement is
    // counted once even if the missing transaction reappears later.
    fn next(&self, old: Option<&Self>) -> Result<(u64, u64)> {
        // The transaction hash fixes its signed terms across evictions and
        // replacements. Only a pending observation may introduce this digest.
        let prior = old.and_then(|record| record.pending_hash.as_ref());
        if (prior.is_some() || self.observation["status"] != "PENDING")
            && self.pending_hash.as_ref() != prior
        {
            return Err(err(CONFLICT));
        }
        let Some(old) = old else { return Ok((1, 0)) };
        let before = &old.observation;
        let after = &self.observation;
        let changed = before["blockHash"] != after["blockHash"];
        if self.binding != old.binding
            || before["genesisHash"] != after["genesisHash"]
            || (old.check_balances && !self.check_balances)
            || (old.check_pool_balances && !self.check_pool_balances)
            || (old.check_pending && !self.check_pending)
            || (before.get("witness").is_some() && after.get("witness").is_none())
            || (before["witness"]["finalizedTagCoversReceipt"] == true
                && (changed || after["witness"]["finalizedTagCoversReceipt"] != true))
        {
            return Err(err(CONFLICT));
        }
        // The RPC verifier checks the intervening headers. Replay must still
        // reject loss, regression or replacement of a saved common checkpoint.
        if let Some(previous) = before.get("finality") {
            let current = after.get("finality").ok_or_else(|| err(CONFLICT))?;
            let was = height(&previous["blockNumber"])?;
            let now = height(&current["blockNumber"])?;
            if now < was || (now == was) != (current["blockHash"] == previous["blockHash"]) {
                return Err(err(CONFLICT));
            }
        }
        if !changed && before != after {
            let mut comparable = after.clone();
            if before["blockHash"].is_null() {
                comparable["status"] = before["status"].clone();
            }
            for field in ["witness", "finality"] {
                if let Some(previous) = before.get(field) {
                    comparable[field] = previous.clone();
                } else {
                    comparable
                        .as_object_mut()
                        .ok_or_else(|| err(CORRUPT))?
                        .remove(field);
                }
            }
            if !old.check_balances && self.check_balances {
                if let Some(settlement) = comparable["settlement"].as_object_mut() {
                    settlement.remove("balances");
                }
            } else if !old.check_pool_balances && self.check_pool_balances {
                if let Some(balances) = comparable["settlement"]
                    .get_mut("balances")
                    .and_then(Value::as_object_mut)
                {
                    balances.remove("poolAudit");
                }
            }
            if before != &comparable {
                return Err(err(CONFLICT));
            }
        }
        if before == after
            && old.check_balances == self.check_balances
            && old.check_pool_balances == self.check_pool_balances
            && old.check_pending == self.check_pending
        {
            return Ok((old.revision, old.reorganizations));
        }
        let lost = changed && !before["blockHash"].is_null();
        Ok((old.revision + 1, old.reorganizations + u64::from(lost)))
    }
}

impl Journal {
    pub(super) fn restore_base(&mut self, record: BaseRecord) -> Result<()> {
        let key = record.key()?;
        let registered = self
            .matches_build(
                "evm:8453",
                &key.0,
                block_hash(&record.observation["genesisHash"])?,
                &record.binding,
            )
            .map_err(|_| err(CORRUPT))?;
        let old = self.base_records.get(&key);
        if old.is_some_and(|old| record.revision == old.revision)
            || (record.revision, record.reorganizations)
                != record.next(old).map_err(|_| err(CORRUPT))?
        {
            return Err(err(CORRUPT));
        }
        if old.is_none() && registered {
            self.unobserved_builds -= 1;
        }
        self.base_records.insert(key, record);
        Ok(())
    }

    pub(crate) fn base_load(&self, tx: &str, binding_hash: &str) -> Result<Option<BaseRecord>> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        Ok(self
            .base_records
            .get(&(tx.to_owned(), binding_hash.to_owned()))
            .cloned())
    }

    #[cfg(test)]
    pub(crate) fn base_record(
        &mut self,
        binding: &Value,
        observation: &Value,
        check_balances: bool,
        expected_revision: u64,
    ) -> Result<BaseRecord> {
        self.base_record_with_pool_checks(
            binding,
            observation,
            check_balances,
            false,
            expected_revision,
        )
    }

    pub(crate) fn base_record_with_pool_checks(
        &mut self,
        binding: &Value,
        observation: &Value,
        check_balances: bool,
        check_pool_balances: bool,
        expected_revision: u64,
    ) -> Result<BaseRecord> {
        let mut observation = observation.clone();
        let pending = observation
            .as_object_mut()
            .ok_or_else(|| err(CORRUPT))?
            .remove("pending");
        let check_pending = pending.is_some();
        let pending_hash = match (pending, observation["status"] == "PENDING") {
            (None | Some(Value::Null), false) => None,
            (Some(summary @ Value::Object(_)), true) => Some(hash(&summary)?),
            _ => return Err(err(CORRUPT)),
        };
        let mut record = BaseRecord {
            schema_version: BaseRecord::schema(
                check_pending,
                check_pool_balances,
                observation.get("finality").is_some(),
            ),
            revision: 0,
            reorganizations: 0,
            check_balances,
            check_pool_balances,
            check_pending,
            pending_hash,
            binding: binding.clone(),
            observation,
        };
        let key = record.key()?;
        let registered = self.matches_build(
            "evm:8453",
            &key.0,
            block_hash(&record.observation["genesisHash"])?,
            &record.binding,
        )?;
        let old = self.base_load(&key.0, &key.1)?;
        if old.as_ref().map_or(0, |r| r.revision) != expected_revision {
            return Err(err(CONFLICT));
        }
        if old.is_none() && !registered && self.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        if record.pending_hash.is_none() {
            record.pending_hash = old.as_ref().and_then(|r| r.pending_hash.clone());
        }
        (record.revision, record.reorganizations) = record.next(old.as_ref())?;
        if record.revision != expected_revision {
            self.append(&record)?;
            if old.is_none() && registered {
                self.unobserved_builds -= 1;
            }
            self.base_records.insert(key, record.clone());
        }
        Ok(record)
    }
}

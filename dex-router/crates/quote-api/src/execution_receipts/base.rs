//! A Base observation can disappear or move. Never treat a stored success as final.
use super::{Journal, MAX_RECORDS};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use xone_domain::{err, hash, Result};

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct BaseRecord {
    schema_version: u32,
    pub revision: u64,
    pub reorganizations: u64,
    pub check_balances: bool,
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

impl BaseRecord {
    fn key(&self) -> Result<(String, String)> {
        let obs = &self.observation;
        let tx = block_hash(&obs["transactionHash"])?;
        block_hash(&obs["genesisHash"])?;
        let mut binding = self.binding.clone();
        let digest = binding
            .as_object_mut()
            .and_then(|map| map.insert("binding_hash".into(), "".into()))
            .ok_or_else(|| err(CORRUPT))?;
        let expected = hash(&("base-v3-split/1", &binding))?;
        if let Some(witness) = obs.get("witness") {
            let covered = witness["finalizedTagCoversReceipt"]
                .as_bool()
                .ok_or_else(|| err(CORRUPT))?;
            if !self.check_balances
                || (covered && obs["status"] == "NOT_OBSERVED")
                || witness
                    != &serde_json::json!({"sources":2, "matched":true, "finalizedTagCoversReceipt":covered})
            {
                return Err(err(CORRUPT));
            }
        }
        if self.schema_version != 2
            || obs.get("witnessCheckpoint").is_some()
            || digest != expected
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
            Some("NOT_OBSERVED")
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
        let Some(old) = old else { return Ok((1, 0)) };
        let before = &old.observation;
        let after = &self.observation;
        let changed = before["blockHash"] != after["blockHash"];
        if self.binding != old.binding
            || before["genesisHash"] != after["genesisHash"]
            || (old.check_balances && !self.check_balances)
            || (before.get("witness").is_some() && after.get("witness").is_none())
            || (before["witness"]["finalizedTagCoversReceipt"] == true
                && (changed || after["witness"]["finalizedTagCoversReceipt"] != true))
        {
            return Err(err(CONFLICT));
        }
        if !changed && before != after {
            let mut comparable = after.clone();
            if let Some(witness) = before.get("witness") {
                comparable["witness"] = witness.clone();
            } else {
                comparable
                    .as_object_mut()
                    .ok_or_else(|| err(CORRUPT))?
                    .remove("witness");
            }
            if !old.check_balances && self.check_balances {
                if let Some(settlement) = comparable["settlement"].as_object_mut() {
                    settlement.remove("balances");
                }
            }
            if before != &comparable {
                return Err(err(CONFLICT));
            }
        }
        if before == after && old.check_balances == self.check_balances {
            return Ok((old.revision, old.reorganizations));
        }
        let lost = changed && !before["blockHash"].is_null();
        Ok((old.revision + 1, old.reorganizations + u64::from(lost)))
    }
}

impl Journal {
    pub(super) fn restore_base(&mut self, record: BaseRecord) -> Result<()> {
        let key = record.key()?;
        let old = self.base_records.get(&key);
        if old.is_some_and(|old| record.revision == old.revision)
            || (record.revision, record.reorganizations)
                != record.next(old).map_err(|_| err(CORRUPT))?
        {
            return Err(err(CORRUPT));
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

    pub(crate) fn base_record(
        &mut self,
        binding: &Value,
        observation: &Value,
        check_balances: bool,
        expected_revision: u64,
    ) -> Result<BaseRecord> {
        let mut record = BaseRecord {
            schema_version: 2,
            revision: 0,
            reorganizations: 0,
            check_balances,
            binding: binding.clone(),
            observation: observation.clone(),
        };
        let key = record.key()?;
        let old = self.base_load(&key.0, &key.1)?;
        if old.as_ref().map_or(0, |r| r.revision) != expected_revision {
            return Err(err(CONFLICT));
        }
        if old.is_none() && self.records.len() + self.base_records.len() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        (record.revision, record.reorganizations) = record.next(old.as_ref())?;
        if record.revision != expected_revision {
            self.append(&record)?;
            self.base_records.insert(key, record.clone());
        }
        Ok(record)
    }
}

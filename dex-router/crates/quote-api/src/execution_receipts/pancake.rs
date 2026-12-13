//! Pancake observations and optional verified plans. Store public terms and
//! commitments, never RPC bodies or a signed transaction.
use super::{
    lfj::{decimal, digest, hex_hash},
    Journal, MAX_RECORDS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    ops::Bound::{Excluded, Unbounded},
};
use xone_domain::{err, hash, Amount, Result};
use xone_execution_plan::pancake_v3::GENESIS;

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Registration {
    quote_id: String,
    preparation_hash: String,
    plan_hash: String,
    binding_hash: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::evm_preparation::review_digest"
    )]
    simulation_review_hash: Option<String>,
    quoted_input: Amount,
    quoted_output: Amount,
    swap: Value,
}

impl Registration {
    pub(crate) fn new(
        quote: &Value,
        preparation: &str,
        binding: &str,
        swap: Value,
        review: Option<&str>,
    ) -> Result<Self> {
        let text = |k: &str| quote[k].as_str().ok_or_else(|| err(CORRUPT));
        let registration = Self {
            quote_id: text("quoteId")?.into(),
            preparation_hash: preparation.into(),
            plan_hash: text("planHash")?.into(),
            binding_hash: binding.into(),
            simulation_review_hash: review.map(str::to_owned),
            quoted_input: text("consumedIn")?.parse()?,
            quoted_output: text("grossBuyAmount")?.parse()?,
            swap,
        };
        registration.validate()?;
        Ok(registration)
    }

    fn schema_version(&self) -> u32 {
        if self.simulation_review_hash.is_some() { 20 } else { 19 }
    }

    fn validate(&self) -> Result<()> {
        let quote = if self.swap["kind"] == "EXACT_OUT" {
            self.quote_id
                .strip_prefix("xo-")
                .ok_or_else(|| err(CORRUPT))?
        } else {
            self.quote_id.as_str()
        };
        if [
            quote,
            &self.preparation_hash,
            &self.plan_hash,
            &self.binding_hash,
        ]
        .iter()
        .any(|s| !digest(s)) || self.simulation_review_hash.as_deref().is_some_and(|s| !digest(s))
        {
            return Err(err(CORRUPT));
        }
        crate::evm_receipt::pancake::validate_registration_swap(
            &self.swap,
            &self.quoted_input,
            &self.quoted_output,
        )
        .map_err(|_| err(CORRUPT))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Checks {
    pub balances: bool,
    pub witness: bool,
    pub finality: bool,
}

impl Checks {
    fn includes(self, old: Self) -> bool {
        (!old.balances || self.balances)
            && (!old.witness || self.witness)
            && (!old.finality || self.finality)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Record {
    schema_version: u32,
    transaction_hash: String,
    checks: Checks,
    revision: u64,
    reorganizations: u64,
    status: String,
    block_number: Option<String>,
    block_hash: Option<String>,
    coverage: Option<String>,
    receipt_digest: Option<String>,
    balances_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    registration: Option<Registration>,
}

impl Record {
    pub(crate) fn new(public: &Value, evidence: &Value, checks: Checks) -> Result<Self> {
        let receipt = &public["receipt"];
        let string = |v: &Value| v.as_str().map(str::to_owned);
        let mined = !receipt.is_null();
        let record = Self {
            schema_version: 18,
            transaction_hash: string(&public["transactionHash"]).ok_or_else(|| err(CORRUPT))?,
            checks,
            revision: 0,
            reorganizations: 0,
            status: string(&public["status"]).ok_or_else(|| err(CORRUPT))?,
            block_number: string(&receipt["blockNumber"]),
            block_hash: string(&receipt["blockHash"]),
            // New checkpoints with unchanged coverage do not fill the journal.
            coverage: string(&public["finality"]["status"]),
            receipt_digest: mined
                .then(|| hash(&(&public["status"], &public["swap"], receipt, evidence)))
                .transpose()?,
            balances_digest: public.get("balances").map(hash).transpose()?,
            registration: None,
        };
        record.validate()?;
        Ok(record)
    }

    fn validate(&self) -> Result<()> {
        if let Some(binding) = &self.registration {
            binding.validate()?;
        }
        let mined = match self.status.as_str() {
            "REGISTERED"
                if self.registration.is_some()
                    && !self.checks.balances
                    && !self.checks.witness
                    && !self.checks.finality =>
            {
                false
            }
            "SUCCESS" | "REVERTED" => true,
            "NOT_OBSERVED" | "PENDING" => false,
            _ => return Err(err(CORRUPT)),
        };
        if self.schema_version != self.registration.as_ref().map_or(18, Registration::schema_version)
            || !hex_hash(&self.transaction_hash)
            || (self.checks.finality && !self.checks.witness)
            || self.block_hash.is_some() != mined
            || self
                .block_hash
                .as_deref()
                .is_some_and(|h| h == GENESIS || !hex_hash(h))
            || self.block_number.is_some() != mined
            || self
                .block_number
                .as_deref()
                .is_some_and(|n| !matches!(decimal(n), Ok(1..)))
            || self.receipt_digest.is_some() != mined
            || self.balances_digest.is_some() != (mined && self.checks.balances)
            || self.receipt_digest.as_deref().is_some_and(|d| !digest(d))
            || self.balances_digest.as_deref().is_some_and(|d| !digest(d))
            || self.coverage.is_some() != (mined && self.checks.finality)
            || !matches!(
                self.coverage.as_deref(),
                None | Some("COVERED" | "NOT_COVERED")
            )
        {
            return Err(err(CORRUPT));
        }
        Ok(())
    }

    fn row(&self) -> Value {
        let mut row = json!({
            "transactionHash":self.transaction_hash,"status":self.status,
            "revision":self.revision,"reorganizations":self.reorganizations,
            "checkBalances":self.checks.balances,"checkWitness":self.checks.witness,
            "checkFinality":self.checks.finality,"blockNumber":self.block_number,
            "blockHash":self.block_hash,"coverage":self.coverage
        });
        if let Some(binding) = &self.registration {
            row["registration"] = json!(binding);
        }
        row
    }
}

#[derive(Default)]
pub(super) struct History {
    latest: BTreeMap<String, Record>,
    // Bind previously seen forks too, including after a disappearance and restart.
    blocks: BTreeMap<(String, String), Record>,
}

impl History {
    pub(super) fn len(&self) -> usize {
        self.latest.len()
    }

    // Recompute counters identically on append and replay. Their maximum
    // values are bounded by the journal byte limit, below JS integer limits.
    fn advance(&self, record: &mut Record) -> Result<()> {
        if let Some(block) = &record.block_hash {
            let key = (record.transaction_hash.clone(), block.clone());
            if let Some(prior) = self.blocks.get(&key) {
                if prior.status != record.status
                    || prior.block_number != record.block_number
                    || prior.receipt_digest != record.receipt_digest
                    || (prior.balances_digest.is_some()
                        && prior.balances_digest != record.balances_digest)
                {
                    return Err(err(CONFLICT));
                }
            }
        }
        let Some(old) = self.latest.get(&record.transaction_hash) else {
            if record.registration.is_some() && record.status != "REGISTERED" {
                return Err(err(CONFLICT));
            }
            record.revision = 1;
            record.reorganizations = 0;
            return Ok(());
        };
        // Registration is a separate atomic transition. It cannot revise a
        // previous observation or revert an observed hash to REGISTERED.
        if old.registration.is_none() && record.registration.is_some() {
            let mut upgraded = old.clone();
            upgraded.registration = record.registration.clone();
            upgraded.schema_version = upgraded.registration.as_ref().map_or(18, Registration::schema_version);
            upgraded.revision = record.revision;
            if upgraded != *record {
                return Err(err(CONFLICT));
            }
        } else if old.registration != record.registration
            || (record.status == "REGISTERED" && old.status != "REGISTERED")
        {
            return Err(err(CONFLICT));
        }
        let lost = old.block_hash.is_some() && old.block_hash != record.block_hash;
        if !record.checks.includes(old.checks)
            || (old.coverage.as_deref() == Some("COVERED")
                && (lost || record.coverage != old.coverage))
        {
            return Err(err(CONFLICT));
        }
        record.revision = old.revision;
        record.reorganizations = old.reorganizations + u64::from(lost);
        if *record != *old {
            record.revision += 1;
        }
        Ok(())
    }

    fn insert(&mut self, record: Record) {
        let tx = record.transaction_hash.clone();
        if let Some(block) = &record.block_hash {
            self.blocks
                .insert((tx.clone(), block.clone()), record.clone());
        }
        self.latest.insert(tx, record);
    }

    pub(super) fn restore(&mut self, mut record: Record) -> Result<()> {
        record.validate()?;
        let expected = (record.revision, record.reorganizations);
        self.advance(&mut record).map_err(|_| err(CORRUPT))?;
        if (record.revision, record.reorganizations) != expected
            || self.latest.get(&record.transaction_hash) == Some(&record)
        {
            return Err(err(CORRUPT));
        }
        self.insert(record);
        Ok(())
    }
}

impl Journal {
    pub(crate) fn pancake_revision(&self, tx: &str, checks: Checks) -> Result<u64> {
        self.require_healthy()?;
        match self.pancake.latest.get(tx) {
            Some(r) if checks.includes(r.checks) => Ok(r.revision),
            Some(_) => Err(err(CONFLICT)),
            None => Ok(0),
        }
    }

    pub(crate) fn register_pancake(
        &mut self,
        tx: &str,
        registration: Registration,
    ) -> Result<Value> {
        self.require_healthy()?;
        let mut record = if let Some(old) = self.pancake.latest.get(tx) {
            if let Some(prior) = &old.registration {
                return if prior == &registration {
                    Ok(old.row())
                } else {
                    Err(err(CONFLICT))
                };
            }
            old.clone()
        } else {
            Record {
                schema_version: registration.schema_version(),
                transaction_hash: tx.to_owned(),
                checks: Checks {
                    balances: false,
                    witness: false,
                    finality: false,
                },
                revision: 0,
                reorganizations: 0,
                status: "REGISTERED".into(),
                block_number: None,
                block_hash: None,
                coverage: None,
                receipt_digest: None,
                balances_digest: None,
                registration: None,
            }
        };
        record.schema_version = registration.schema_version();
        record.registration = Some(registration);
        record.validate()?;
        let revision = record.revision;
        self.store_pancake(record, revision)
    }

    pub(crate) fn observe_pancake(
        &mut self,
        mut record: Record,
        expected: u64,
        swap: &Value,
    ) -> Result<Value> {
        if let Some(registration) = self
            .pancake
            .latest
            .get(&record.transaction_hash)
            .and_then(|r| r.registration.as_ref())
        {
            if record.status != "NOT_OBSERVED" && swap != &registration.swap {
                return Err(err(CONFLICT));
            }
            record.schema_version = registration.schema_version();
            record.registration = Some(registration.clone());
        }
        self.store_pancake(record, expected)
    }

    fn store_pancake(&mut self, mut record: Record, expected: u64) -> Result<Value> {
        if self.pancake_revision(&record.transaction_hash, record.checks)? != expected {
            return Err(err(CONFLICT));
        }
        if expected == 0 && self.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        self.pancake.advance(&mut record)?;
        let row = record.row();
        if record.revision != expected {
            self.append(&record)?;
            self.pancake.insert(record);
        }
        Ok(row)
    }

    pub(crate) fn pancake_page(&self, after: Option<String>, limit: usize) -> Result<Value> {
        self.require_healthy()?;
        let rows = &self.pancake.latest;
        if !(1..=16).contains(&limit) || after.as_ref().is_some_and(|tx| !rows.contains_key(tx)) {
            return Err(err("INVALID_RECEIPT_REQUEST"));
        }
        let mut page = rows.range((Excluded(after.unwrap_or_default()), Unbounded));
        let items: Vec<_> = page.by_ref().take(limit).map(|(_, r)| r.row()).collect();
        let next = if page.next().is_some() {
            items.last().map(|row| &row["transactionHash"])
        } else {
            None
        };
        Ok(json!({"items":items,"nextAfter":next}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(block: u64, covered: bool) -> Record {
        let public = json!({"transactionHash":format!("0x{:064x}",1),
            "status":"SUCCESS","receipt":{"blockNumber":"12","blockHash":format!("0x{block:064x}")},
            "balances":{"nonce":"1"},"finality":{"status":if covered {"COVERED"} else {"NOT_COVERED"}}});
        Record::new(
            &public,
            &json!({"transactionIndex":"0x0"}),
            Checks {
                balances: true,
                witness: true,
                finality: true,
            },
        )
        .unwrap()
    }

    #[test]
    fn registration_upgrades_an_observed_hash_without_replacing_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let mut j = Journal::open(&path, 4).unwrap();
        let a = observed(2, true);
        let tx = a.transaction_hash.clone();
        let terms = json!({
            "kind":"EXACT_IN", "payer":"0xe81df632060dd2e5890d22bbe46354d7f64fa77d",
            "recipient":"0x0000000000000000000000000000000000000034",
            "pool":"0x09e5bb45850ceb9a86cb85a1eccce6c36a697f31",
            "sellToken":"0x254dffcd3277c0b1660f6d42efbb754edababc2b",
            "buyToken":"0x5b1869d9a4c187f2eaa108f3062412ecf0526b24",
            "deadline":"1797165541","feeTier":"3000","gasLimit":"500000","inputLimit":"10000",
            "outputLimit":"9919","nonce":"1","maxFeePerGas":"3000000000","maxPriorityFeePerGas":"1000000000"
        });
        let registration = Registration::new(
            &json!({
                "quoteId":"aa".repeat(32),"planHash":"bb".repeat(32),
                "consumedIn":"10000","grossBuyAmount":"9969"
            }),
            &"cc".repeat(32),
            &"dd".repeat(32),
            terms.clone(),
            None,
        )
        .unwrap();
        j.store_pancake(a.clone(), 0).unwrap();
        let row = j.register_pancake(&tx, registration.clone()).unwrap();
        assert_eq!(row["revision"], 2);
        assert_eq!(row["coverage"], "COVERED");
        drop(j);
        let mut j = Journal::open(&path, 4).unwrap();
        assert_eq!(j.register_pancake(&tx, registration.clone()).unwrap(), row);
        assert_eq!(j.observe_pancake(a.clone(), 2, &terms).unwrap(), row);
        assert_eq!(
            j.observe_pancake(a.clone(), 1, &terms).unwrap_err().0,
            CONFLICT
        );
        assert_eq!(j.observe_pancake(a, 2, &json!({})).unwrap_err().0, CONFLICT);
        let mut changed = registration;
        changed.plan_hash = "ee".repeat(32);
        assert_eq!(j.register_pancake(&tx, changed).unwrap_err().0, CONFLICT);
        assert_eq!(j.sequence, 2);
        for (key, value) in [
            ("pool", json!(GENESIS)),
            ("gasLimit", json!("21000")),
            ("nonce", json!(u64::MAX.to_string())),
        ] {
            let mut corrupt = j.pancake.latest[&tx].clone();
            corrupt.registration.as_mut().unwrap().swap[key] = value;
            assert_eq!(corrupt.validate().unwrap_err().0, CORRUPT);
        }

        // Upgrade the same observation in an independent journal. Once a
        // review is attached, later observations and restarts must retain it.
        let path = dir.path().join("reviewed");
        let mut reviewed = Journal::open(&path, 4).unwrap();
        let legacy = j.pancake.latest[&tx].registration.clone().unwrap();
        let mut binding = legacy.clone();
        binding.simulation_review_hash = Some("11".repeat(32));
        assert_eq!(j.register_pancake(&tx, binding.clone()).unwrap_err().0, CONFLICT);
        reviewed.store_pancake(observed(2, false), 0).unwrap();
        let row = reviewed.register_pancake(&tx, binding.clone()).unwrap();
        assert_eq!(row["registration"]["simulationReviewHash"], "11".repeat(32));
        assert_eq!(reviewed.pancake.latest[&tx].schema_version, 20);
        let updated = reviewed.observe_pancake(observed(3, true), 2, &terms).unwrap();
        assert_eq!(updated["registration"], row["registration"]);
        drop(reviewed);
        let mut reopened = Journal::open(&path, 4).unwrap();
        assert_eq!(reopened.register_pancake(&tx, binding.clone()).unwrap(), updated);
        assert_eq!(reopened.register_pancake(&tx, legacy).unwrap_err().0, CONFLICT);
        binding.simulation_review_hash = Some("22".repeat(32));
        assert_eq!(reopened.register_pancake(&tx, binding).unwrap_err().0, CONFLICT);
        let mut corrupt = reopened.pancake.latest[&tx].clone();
        for value in [Value::Null, json!(""), json!("AA".repeat(32))] {
            let mut invalid = json!(corrupt);
            invalid["registration"]["simulationReviewHash"] = value;
            assert!(serde_json::from_value::<Record>(invalid).is_err());
        }
        corrupt.schema_version = 19;
        assert_eq!(corrupt.validate().unwrap_err().0, CORRUPT);
    }

    #[test]
    fn pancake_replay_preserves_forks_and_rejects_late_observations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let mut j = Journal::open(&path, 4).unwrap();
        let a = observed(2, false);
        let b = observed(3, false);
        j.store_pancake(a.clone(), 0).unwrap();
        j.store_pancake(a.clone(), 1).unwrap();
        assert_eq!(j.sequence, 1);
        assert_eq!(j.store_pancake(b.clone(), 1).unwrap()["reorganizations"], 1);
        assert_eq!(j.store_pancake(a.clone(), 1).unwrap_err().0, CONFLICT);
        drop(j);
        let mut j = Journal::open(&path, 4).unwrap();
        let mut changed = a.clone();
        changed.balances_digest = Some(hash(&"other").unwrap());
        assert_eq!(j.store_pancake(changed, 2).unwrap_err().0, CONFLICT);
        let mut changed = a.clone();
        changed.receipt_digest = Some(hash(&"wrong position").unwrap());
        assert_eq!(j.store_pancake(changed, 2).unwrap_err().0, CONFLICT);
        let covered = observed(2, true);
        assert_eq!(
            j.store_pancake(covered.clone(), 2).unwrap()["reorganizations"],
            2
        );
        assert_eq!(j.store_pancake(a, 3).unwrap_err().0, CONFLICT);
        assert_eq!(j.store_pancake(b, 3).unwrap_err().0, CONFLICT);
        assert_eq!(j.store_pancake(covered, 3).unwrap()["revision"], 3);
        assert_eq!(j.sequence, 3);
    }

    #[test]
    fn pancake_rejects_structurally_invalid_even_with_valid_hash_chain() {
        for fault in [
            "revision",
            "reorg",
            "checks",
            "block",
            "genesis",
            "coverage",
            "digest",
            "duplicate",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("journal");
            let mut j = Journal::open(&path, 4).unwrap();
            let mut r = observed(2, true);
            r.revision = 1;
            match fault {
                "revision" => r.revision = 2,
                "reorg" => r.reorganizations = 1,
                "checks" => r.checks.witness = false,
                "block" => r.block_number = Some("012".into()),
                "genesis" => r.block_hash = Some(GENESIS.into()),
                "coverage" => r.coverage = None,
                "digest" => r.balances_digest = None,
                "duplicate" => j.append(&r).unwrap(),
                _ => unreachable!(),
            }
            j.append(&r).unwrap();
            drop(j);
            assert!(
                matches!(Journal::open(&path,4),Err(e) if e.0==CORRUPT),
                "{fault}"
            );
        }
    }
}

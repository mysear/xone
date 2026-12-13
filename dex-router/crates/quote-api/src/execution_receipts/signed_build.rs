//! A wallet signature was checked during build. This is a local binding,
//! not a send intent or evidence that a node has seen the transaction.
use super::{
    lfj::{digest, hex_hash},
    Journal, MAX_RECORDS,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::ops::Bound::{Excluded, Unbounded};
use xone_domain::{err, hash, Amount, Result};
use xone_execution_preparation::{evm::intrinsic_gas_lower_bound, evm_native_cost::reserve};

const CORRUPT: &str = "RECEIPT_JOURNAL_CORRUPT";
const CONFLICT: &str = "RECEIPT_JOURNAL_CONFLICT";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct SignedBuild {
    schema_version: u32,
    pub chain_key: String,
    pub genesis_hash: String,
    pub transaction_hash: String,
    pub quote_id: String,
    pub binding: Value,
    // Omit both fields entirely when rehashing existing v11 journals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preview: Option<Preview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    review_hash: Option<String>,
}

// Strict allowlist: never retain the envelope, signed bytes or an RPC response.
#[derive(Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Preview {
    spent: Amount,
    received: Amount,
    nonce: u64,
    gas_limit: u64,
    max_fee_per_gas: Amount,
    max_priority_fee_per_gas: Amount,
}

// Only expose recovery keys and the most recent local observation. In
// particular, never copy full transaction bindings into a recovery page.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SignedBuildSummary {
    pub transaction_hash: String,
    pub binding_hash: String,
    pub quote_id: String,
    pub status: String,
    pub revision: u64,
    pub reorganizations: u64,
}

impl SignedBuild {
    fn review_digest(&self) -> Result<String> {
        hash(&(
            "evm-registration-review/1",
            &self.chain_key,
            &self.genesis_hash,
            &self.transaction_hash,
            &self.quote_id,
            &self.binding["binding_hash"],
            &self.preview,
        ))
    }

    pub(crate) fn registration_review(&self) -> Result<Option<Value>> {
        let bad = || err(CORRUPT);
        let p = match (self.schema_version, &self.preview, &self.review_hash) {
            (11, None, None) => return Ok(None),
            (12, Some(p), Some(id)) if *id == self.review_digest()? => p,
            _ => return Err(bad()),
        };
        let b = &self.binding;
        let data = b["transaction"]["data"].as_str().ok_or_else(bad)?;
        if p.spent == Amount::zero()
            || p.received == Amount::zero()
            || p.nonce == u64::MAX
            || p.gas_limit < intrinsic_gas_lower_bound(data).map_err(|_| bad())?
            || p.gas_limit > 5_000_000
            || p.max_priority_fee_per_gas > p.max_fee_per_gas
            || reserve(p.gas_limit, &p.max_fee_per_gas).is_err()
        {
            return Err(bad());
        }
        let mixed = b.get("lfj_first").is_some();
        // Both the selector and the complete ABI are validated in key().
        let exact_out = if mixed {
            data.starts_with("0xaf8363a6")
        } else {
            b["exact_out"].as_bool().ok_or_else(bad)?
        };
        let mut review = json!({
            "kind":if exact_out {"EXACT_OUT"} else {"EXACT_IN"},
            "spent":p.spent,"received":p.received,"maxInput":b["max_input"],"minOutput":b["min_output"],
            "nonce":p.nonce.to_string(),"gasLimit":p.gas_limit.to_string(),
            "maxFeePerGas":p.max_fee_per_gas,"maxPriorityFeePerGas":p.max_priority_fee_per_gas
        });
        if self.chain_key == "evm:8453" {
            crate::evm_receipt::review_split(b, &p.spent, &p.received, &mut review)
                .map_err(|_| bad())?;
        } else {
            if b["max_input"] != p.spent.to_string()
                || b["expected_output"] != p.received.to_string()
            {
                return Err(bad());
            }
            if mixed {
                review["intermediateSurplus"] = b["intermediate_surplus"].clone();
                if exact_out {
                    review["midInput"] = b["mid_input"].clone();
                }
            }
        }
        Ok(Some(review))
    }

    fn key(&self) -> Result<(String, String)> {
        let binding = &self.binding;
        if !hex_hash(&self.genesis_hash)
            || !hex_hash(&self.transaction_hash)
            || !digest(self.quote_id.strip_prefix("xo-").unwrap_or(&self.quote_id))
            || binding["transaction"]["chain_key"] != self.chain_key
            || !binding["executor"]["code_sha256"]
                .as_str()
                .is_some_and(digest)
        {
            return Err(err(CORRUPT));
        }
        match self.chain_key.as_str() {
            "evm:8453" => {
                crate::evm_receipt::validate_base_binding(binding).map_err(|_| err(CORRUPT))?;
                let mut unsigned = binding.clone();
                unsigned["binding_hash"] = "".into();
                if binding["binding_hash"] != hash(&("base-v3-split/1", unsigned))? {
                    return Err(err(CORRUPT));
                }
            }
            "evm:43114" => xone_simulation::lfj_settlement::validate_receipt_binding(binding)
                .map_err(|_| err(CORRUPT))?,
            _ => return Err(err(CORRUPT)),
        }
        self.registration_review()?;
        Ok((self.chain_key.clone(), self.transaction_hash.clone()))
    }
}

impl Journal {
    pub(crate) fn signed_build_page(
        &self,
        chain: &str,
        genesis: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<SignedBuildSummary>, Option<String>)> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        let invalid = || err("INVALID_RECEIPT_REQUEST");
        if !matches!(chain, "evm:8453" | "evm:43114")
            || !(1..=16).contains(&limit)
            || after.is_some_and(|hash| !hex_hash(hash))
        {
            return Err(invalid());
        }
        let start = (chain.to_owned(), after.unwrap_or_default().to_owned());
        let wrong_genesis = || err("EVM_RPC_WRONG_GENESIS");
        if !hex_hash(genesis) {
            return Err(wrong_genesis());
        }
        if after.is_some()
            && self
                .signed_builds
                .get(&start)
                .ok_or_else(invalid)?
                .genesis_hash
                != genesis
        {
            return Err(wrong_genesis());
        }
        let mut rows: Vec<SignedBuildSummary> = Vec::with_capacity(limit);
        // Seek directly to the cursor. The additional matching row only
        // establishes that there is a next page, even for an exact multiple.
        for ((key, tx), build) in self.signed_builds.range((Excluded(start), Unbounded)) {
            if key != chain {
                break;
            }
            if build.genesis_hash != genesis {
                return Err(wrong_genesis());
            }
            if rows.len() == limit {
                let cursor = rows.last().ok_or_else(invalid)?.transaction_hash.clone();
                return Ok((rows, Some(cursor)));
            }
            let id = build.binding["binding_hash"]
                .as_str()
                .ok_or_else(|| err(CORRUPT))?;
            let lookup = (tx.clone(), id.to_owned());
            let (status, revision, reorganizations) = if chain == "evm:8453" {
                match self.base_records.get(&lookup) {
                    Some(record) => (
                        record.observation["status"]
                            .as_str()
                            .ok_or_else(|| err(CORRUPT))?,
                        record.revision,
                        record.reorganizations,
                    ),
                    None => ("REGISTERED", 0, 0),
                }
            } else {
                match self
                    .lfj_external
                    .get(&lookup)
                    .map(|history| &history.latest)
                {
                    Some(record) => (record.status(), record.revision, record.reorganizations),
                    None => ("REGISTERED", 0, 0),
                }
            };
            rows.push(SignedBuildSummary {
                transaction_hash: lookup.0,
                binding_hash: lookup.1,
                quote_id: build.quote_id.clone(),
                status: status.into(),
                revision,
                reorganizations,
            });
        }
        Ok((rows, None))
    }

    pub(crate) fn signed_build(&self, chain: &str, tx: &str) -> Result<Option<SignedBuild>> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        Ok(self.signed_builds.get(&(chain.into(), tx.into())).cloned())
    }

    // A previously observed transaction may have been queried with a caller-
    // supplied binding. Check every matching key before attaching a quote.
    fn already_observed(&self, build: &SignedBuild) -> Result<bool> {
        let tx = &build.transaction_hash;
        let start = (tx.clone(), String::new());
        let mut found = false;
        match build.chain_key.as_str() {
            "evm:8453" => {
                for ((hash, _), r) in self.base_records.range(start..) {
                    if hash != tx {
                        break;
                    }
                    if r.binding != build.binding
                        || r.observation["genesisHash"] != build.genesis_hash
                    {
                        return Err(err(CONFLICT));
                    }
                    found = true;
                }
            }
            "evm:43114" => {
                for ((hash, _), history) in self.lfj_external.range(start..) {
                    if hash != tx {
                        break;
                    }
                    let r = &history.latest;
                    if r.binding != build.binding || r.genesis_hash != build.genesis_hash {
                        return Err(err(CONFLICT));
                    }
                    found = true;
                }
            }
            _ => return Err(err(CORRUPT)),
        }
        Ok(found)
    }

    pub(super) fn restore_signed_build(&mut self, build: SignedBuild) -> Result<()> {
        let key = build.key()?;
        if self.signed_builds.contains_key(&key) {
            return Err(err(CORRUPT));
        }
        if !self.already_observed(&build).map_err(|_| err(CORRUPT))? {
            self.unobserved_builds += 1;
        }
        self.signed_builds.insert(key, build);
        Ok(())
    }

    pub(crate) fn register_reviewed_build(
        &mut self,
        chain: &str,
        genesis: &str,
        response: &Value,
    ) -> Result<()> {
        let bad = || err("INVALID_BUILD_REQUEST");
        let (sim, fees) = match chain {
            "evm:8453" => (&response["baseSimulation"], &response["opFees"]["estimate"]),
            "evm:43114" => (&response["lfjSimulation"], &response["lfjFees"]),
            _ => return Err(bad()),
        };
        let envelope = &response["signedEnvelope"];
        if envelope["signatureVerified"] != true
            || envelope["templateMatched"] != true
            || envelope["bindingPersisted"] != true
            || sim["status"] != "SUCCEEDED"
            || response["bindingHash"] != response["binding"]["binding_hash"]
        {
            return Err(bad());
        }
        let text = |v: &Value| v.as_str().map(str::to_owned).ok_or_else(bad);
        let quantity = |v: &Value| {
            let raw = v.as_str().ok_or_else(bad)?;
            let n = raw.parse::<u64>().map_err(|_| bad())?;
            if n.to_string() != raw {
                return Err(bad());
            }
            Ok(n)
        };
        let amount = |v: &Value| {
            v.as_str()
                .ok_or_else(bad)?
                .parse::<Amount>()
                .map_err(|_| bad())
        };
        let mut build = SignedBuild {
            schema_version: 12,
            chain_key: chain.into(),
            genesis_hash: genesis.into(),
            transaction_hash: text(&envelope["transactionHash"])?,
            quote_id: text(&response["quoteId"])?,
            binding: response["binding"].clone(),
            preview: Some(Preview {
                spent: amount(&sim["spent"])?,
                received: amount(&sim["received"])?,
                nonce: quantity(&fees["nonce"])?,
                gas_limit: quantity(&fees["gasLimit"])?,
                max_fee_per_gas: amount(&fees["maxFeePerGas"])?,
                max_priority_fee_per_gas: amount(&fees["maxPriorityFeePerGas"])?,
            }),
            review_hash: None,
        };
        build.review_hash = Some(build.review_digest()?);
        if build.registration_review()?.ok_or_else(bad)?["kind"] != response["quoteKind"] {
            return Err(bad());
        }
        self.insert_signed_build(build)
    }

    #[cfg(test)]
    pub(crate) fn register_signed_build(
        &mut self,
        chain: &str,
        genesis: &str,
        tx: &str,
        quote_id: &str,
        binding: &Value,
    ) -> Result<()> {
        let build = SignedBuild {
            schema_version: 11,
            chain_key: chain.into(),
            genesis_hash: genesis.into(),
            transaction_hash: tx.into(),
            quote_id: quote_id.into(),
            binding: binding.clone(),
            preview: None,
            review_hash: None,
        };
        self.insert_signed_build(build)
    }

    fn insert_signed_build(&mut self, build: SignedBuild) -> Result<()> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        let key = build.key()?;
        if let Some(old) = self.signed_builds.get(&key) {
            // A legacy registration is immutable. Do not invent an original
            // estimate from a retry against a potentially later chain head.
            return if old == &build
                || (old.schema_version == 11
                    && old.genesis_hash == build.genesis_hash
                    && old.quote_id == build.quote_id
                    && old.binding == build.binding)
            {
                Ok(())
            } else {
                Err(err(CONFLICT))
            };
        }
        let observed = self.already_observed(&build)?;
        if !observed && self.record_count() >= MAX_RECORDS {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        self.append(&build)?;
        if !observed {
            self.unobserved_builds += 1;
        }
        self.signed_builds.insert(key, build);
        Ok(())
    }

    // Run at commit as well as at replay. A registration can race the
    // read-only RPC calls between loading and writing the observation.
    pub(super) fn matches_build(
        &self,
        chain: &str,
        tx: &str,
        genesis: &str,
        binding: &Value,
    ) -> Result<bool> {
        let Some(build) = self.signed_builds.get(&(chain.into(), tx.into())) else {
            return Ok(false);
        };
        if build.genesis_hash != genesis || &build.binding != binding {
            return Err(err(CONFLICT));
        }
        Ok(true)
    }
}

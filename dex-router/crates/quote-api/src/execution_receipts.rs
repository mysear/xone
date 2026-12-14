//! Fsynced local receipt journal; a send intent is durable before any RPC submission.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};
use xone_domain::{err, hash, Result};
use xone_execution_plan::Context;
mod base;
mod capacity;
#[cfg(test)]
mod capacity_tests;
mod expiry;
mod failure;
mod lfj;
mod lfj_external;
pub(crate) mod pancake;
mod settlement;
mod signed_build;
mod signed_solana;
pub(crate) mod submission;
pub(crate) use base::BaseRecord;
pub use lfj::LfjReplayJournal;
pub(crate) use signed_build::{SignedBuild, SignedBuildSummary};
pub(crate) use signed_solana::finalized_headers;

const MAX_RECORDS: usize = 4096;
const MAX_JOURNAL_BYTES: u64 = 16 << 20;
const MAX_ENTRY_BYTES: usize = 64 << 10;
const MAX_ANCESTRY_BYTES: usize = 32 << 10;
pub(crate) const MAX_BLOCK_SIGNATURES: usize = 65_536;
pub(crate) const MAX_SETTLEMENT_LINKS: usize = 160;

pub(crate) fn valid_blockhash(s: &str) -> bool {
    s.len() <= 44 && xone_domain::raydium::validate_pubkey(s).is_ok()
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum State {
    Submitting,
    Submitted,
    Unknown,
    Processed,
    ReceiptPending,
    Confirmed,
    Finalized,
    Failed,
    Expired,
    SettlementMismatch,
}
impl State {
    // A later history lookup can still find a fill after expiry.
    pub(crate) fn refreshable(&self) -> bool {
        !matches!(
            self,
            Self::Finalized | Self::Failed | Self::SettlementMismatch
        )
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Receipt {
    pub schema_version: u32,
    pub signature: String,
    pub transaction_sha256: String,
    pub signed_transaction: String,
    pub context: Context,
    pub genesis_hash: String,
    pub quote_id: String,
    pub preparation: Value,
    pub evidence_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_preflight: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) local_send_skipped: Option<String>,
    pub state: State,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub confirmation_status: Option<String>,
    pub slot: Option<u64>,
    pub settlement: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_fee: Option<Value>,
    pub error: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness: Option<Value>,
}
impl Receipt {
    // This local fact is separate from external observations of the same
    // signature. It can only be established by the initial dispatch guard.
    fn validate_local_skip(&self, old: Option<&Self>) -> Result<()> {
        let was_skipped = old.and_then(|r| r.local_send_skipped.as_deref());
        let reason = self.local_send_skipped.as_deref();
        let marker = self
            .error
            .as_ref()
            .is_some_and(|e| e["code"] == "TRANSACTION_LOCAL_SEND_SKIPPED");
        let invalid = || err("RECEIPT_TRANSITION_INVALID");
        if was_skipped == reason && !marker {
            return Ok(());
        }
        if was_skipped.is_some()
            || self.schema_version != 5
            || !marker
            || !matches!(reason, Some("QUOTE_EXPIRED" | "QUOTE_STATE_CHANGED"))
            || (reason == Some("QUOTE_EXPIRED")) != (self.updated_at_ms >= self.context.deadline_ms)
        {
            return Err(invalid());
        }
        let mut expected = old
            .filter(|r| r.state == State::Submitting)
            .ok_or_else(invalid)?
            .clone();
        expected.state = State::Unknown;
        expected.updated_at_ms = self.updated_at_ms;
        expected.local_send_skipped = self.local_send_skipped.clone();
        expected.error = Some(json!({"code":"TRANSACTION_LOCAL_SEND_SKIPPED","reason":reason}));
        if &expected != self {
            return Err(invalid());
        }
        Ok(())
    }

    // Only the canonical encoded path can use the additional space. Do not
    // expand the allowance for unrelated receipt fields or journal padding.
    fn entry_limit(&self) -> Result<usize> {
        if self.schema_version >= 4 {
            if let Some(path) = self
                .witness
                .as_ref()
                .and_then(|w| w["block"].get("ancestry"))
            {
                let bytes = serde_json::to_vec(path).map_err(|_| err("RECEIPT_JOURNAL_CORRUPT"))?;
                if bytes.len() > MAX_ANCESTRY_BYTES {
                    return Err(err("RECEIPT_JOURNAL_LIMIT"));
                }
                return Ok(MAX_ENTRY_BYTES + bytes.len());
            }
        }
        Ok(MAX_ENTRY_BYTES)
    }

    fn unobserved_height(&self) -> Option<u64> {
        let error = self.error.as_ref()?;
        if error["code"] != "SIGNATURE_NOT_OBSERVED" {
            return None;
        }
        let last = self.preparation["lastValidBlockHeight"].as_u64()?;
        let height = error["height"].as_u64()?;
        match self.state {
            State::Unknown if height <= last => Some(height),
            State::Expired if height > last => Some(height),
            _ => None,
        }
    }
    fn identity(&self) -> Result<String> {
        let mut identity = json!({"schemaVersion":self.schema_version,"signature":self.signature,"transactionSha256":self.transaction_sha256,"signedTransaction":self.signed_transaction,"context":self.context,"genesisHash":self.genesis_hash,"quoteId":self.quote_id,"preparation":self.preparation,"evidenceHash":self.evidence_hash,"createdAtMs":self.created_at_ms});
        // Absent on old v1 journals: keep their identity and entry hashes exact.
        if let Some(witness) = &self.fee_preflight {
            identity["feePreflight"] = witness.clone();
        }
        hash(&identity)
    }
    fn validate_sources(&self, primary: &str, witness: &str) -> Result<()> {
        let invalid = || err("RECEIPT_WITNESS_INVALID");
        if !lfj::digest(primary)
            || !lfj::digest(witness)
            || primary == witness
            || self
                .fee_preflight
                .as_ref()
                .and_then(|fee| fee.get("finalizedBlockReview"))
                .is_some_and(|review| {
                    review["primaryFingerprint"] != primary
                        || (!review["witnessFingerprint"].is_null()
                            && review["witnessFingerprint"] != witness)
                })
            || self
                .preparation
                .get("rpcSourceSelection")
                .is_some_and(|source| {
                    source["policy"] != "ONE_ENDPOINT_PER_ATTEMPT"
                        || source["selectedSourceFingerprint"] != primary
                })
        {
            return Err(invalid());
        }
        Ok(())
    }
    // The witness commits to the original intent and the exact terminal outcome.
    // Observation time is not evidence and may differ after a restart.
    pub(crate) fn witness_for(&self, primary: &str, witness: &str) -> Result<Value> {
        let invalid = || err("RECEIPT_WITNESS_INVALID");
        let slot = self.slot.ok_or_else(invalid)?;
        self.validate_sources(primary, witness)?;
        if self.confirmation_status.as_deref() != Some("finalized") {
            return Err(invalid());
        }
        match (
            &self.state,
            &self.settlement,
            &self.failure_fee,
            &self.error,
        ) {
            (State::Finalized, Some(fill), None, None)
                if fill["verified"] == true
                    && fill["transactionSha256"] == self.transaction_sha256 => {}
            (State::Failed, None, Some(fee), Some(error))
                if fee["transactionSha256"] == self.transaction_sha256
                    && fee["signature"] == self.signature
                    && fee["slot"] == slot
                    && fee["observedNativeRollbackMatched"] == true
                    && fee["observedTokenRollbackMatched"] == true
                    && fee["settlementApplied"] == false
                    && error["code"] == "ONCHAIN_TRANSACTION_FAILED"
                    && !error["detail"].is_null()
                    && fee["onchainError"] == error["detail"] => {}
            _ => return Err(invalid()),
        }
        let observation = hash(&(
            "xone-solana-receipt-witness/1",
            self.identity()?,
            primary,
            witness,
            slot,
            &self.state,
            &self.confirmation_status,
            &self.settlement,
            &self.failure_fee,
            &self.error,
        ))?;
        Ok(
            json!({"primaryFingerprint":primary,"witnessFingerprint":witness,
            "slot":slot,"observationHash":observation}),
        )
    }
    // Commit the ordered block observation without persisting other signatures.
    // Retain the v1 digest as an input so all terminal and intent checks apply.
    pub(crate) fn block_witness_for(
        &self,
        primary: &str,
        witness: &str,
        block: &Value,
    ) -> Result<Value> {
        let mut proof = self.witness_for(primary, witness)?;
        let invalid = || err("RECEIPT_WITNESS_INVALID");
        let blockhash = block["blockhash"].as_str().ok_or_else(invalid)?;
        let previous = block["previousBlockhash"].as_str().ok_or_else(invalid)?;
        let count = block["signatureCount"].as_u64().ok_or_else(invalid)?;
        let linked = self.schema_version >= 4;
        if block.as_object().map(|v| v.len()) != Some(if linked { 7 } else { 6 })
            || !valid_blockhash(blockhash)
            || !valid_blockhash(previous)
            || blockhash == previous
            || block["parentSlot"].as_u64().ok_or_else(invalid)? >= self.slot.ok_or_else(invalid)?
            || count > MAX_BLOCK_SIGNATURES as u64
            || block["signatureIndex"].as_u64().ok_or_else(invalid)? >= count
            || !lfj::digest(block["signaturesHash"].as_str().ok_or_else(invalid)?)
        {
            return Err(invalid());
        }
        if linked {
            signed_solana::validate_ancestry(&self.preparation, block)?;
        }
        proof["observationHash"] = json!(hash(&(
            "xone-solana-receipt-witness/2",
            &proof["observationHash"],
            block,
        ))?);
        proof["block"] = block.clone();
        Ok(proof)
    }
    pub fn public(&self) -> Value {
        let mut public = json!({"signature":self.signature,"transactionSha256":self.transaction_sha256,"chainKey":self.context.chain_key,"caller":self.context.caller,"recipient":self.context.recipient,"sellToken":self.context.sell_token,"buyToken":self.context.buy_token,"quoteId":self.quote_id,"preparationHash":self.preparation["preparationHash"],"evidenceHash":self.evidence_hash,"feePreflight":self.fee_preflight,"state":self.state,"createdAtMs":self.created_at_ms,"updatedAtMs":self.updated_at_ms,"confirmationStatus":self.confirmation_status,"slot":self.slot,"settlement":self.settlement,"failureFee":self.failure_fee,"error":self.error,"witness":self.witness,"signed":true,"sendAttempted":true,"productionReady":false});
        if let Some(reason) = &self.local_send_skipped {
            public["sendAttempted"] = json!(false);
            public["localSendSkipped"] = json!(reason);
        }
        // Let a browser with a pinned v1 receipt verify the predecessor of
        // this proof. Keep the duplicate digest out of the journal.
        if let Some(w) = self.witness.as_ref().filter(|w| w.get("block").is_some()) {
            let legacy = self.witness_for(
                w["primaryFingerprint"].as_str().unwrap_or_default(),
                w["witnessFingerprint"].as_str().unwrap_or_default(),
            );
            public["legacyObservationHash"] = match legacy {
                Ok(proof) => proof["observationHash"].clone(),
                Err(_) => Value::Null,
            };
        }
        public
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Entry<T> {
    sequence: u64,
    previous_hash: String,
    receipt: T,
    entry_hash: String,
}
// Untagged so Solana v1 records retain exactly their original hash inputs.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum StoredReceipt {
    Solana(Box<Receipt>),
    Base(BaseRecord),
    Lfj(lfj::Record),
    LfjBranch(lfj::Branch),
    LfjExternal(lfj_external::Record),
    SignedBuild(SignedBuild),
    Pancake(pancake::Record),
}
pub struct Journal {
    file: File,
    submissions: BTreeMap<String, submission::Flight>,
    records: BTreeMap<String, Receipt>,
    base_records: BTreeMap<(String, String), BaseRecord>,
    lfj_records: BTreeMap<u64, lfj::Record>,
    lfj_blocks: BTreeMap<String, String>,
    lfj_chain: lfj::Chain,
    lfj_external: BTreeMap<(String, String), lfj_external::History>,
    signed_builds: BTreeMap<(String, String), SignedBuild>,
    pancake: pancake::History,
    // Registration and the matching receipt occupy one logical slot.
    unobserved_builds: usize,
    sequence: u64,
    last_hash: String,
    max_pending: usize,
    bytes: u64,
    healthy: bool,
}
impl Journal {
    fn record_count(&self) -> usize {
        self.records.len()
            + self.base_records.len()
            + self.lfj_records.len()
            + self.lfj_chain.len()
            + self.lfj_external.len()
            + self.unobserved_builds
            + self.pancake.len()
    }
    pub fn open(path: &Path, max_pending: usize) -> Result<Self> {
        if !(1..=256).contains(&max_pending) {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(err("RECEIPT_JOURNAL_PATH"));
        }
        if std::fs::metadata(path).is_ok_and(|m| !m.is_file()) {
            return Err(err("RECEIPT_JOURNAL_PATH"));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
        }
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let existed = path.exists();
        let mut file = options
            .open(path)
            .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
        if !existed {
            file.sync_all()
                .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
            if let Some(parent) = path.parent() {
                for directory in parent.ancestors() {
                    if directory.as_os_str().is_empty() {
                        break;
                    }
                    File::open(directory)
                        .and_then(|d| d.sync_all())
                        .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
                }
            }
        }
        file.try_lock().map_err(|_| err("RECEIPT_JOURNAL_IN_USE"))?;
        let metadata = file
            .metadata()
            .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
        if !metadata.is_file() {
            return Err(err("RECEIPT_JOURNAL_PATH"));
        }
        let size = metadata.len();
        if size > MAX_JOURNAL_BYTES {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_JOURNAL_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
        if bytes.len() as u64 > MAX_JOURNAL_BYTES {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        let mut journal = Self {
            file,
            submissions: BTreeMap::new(),
            records: BTreeMap::new(),
            base_records: BTreeMap::new(),
            lfj_records: BTreeMap::new(),
            lfj_blocks: BTreeMap::new(),
            lfj_chain: lfj::Chain::default(),
            lfj_external: BTreeMap::new(),
            signed_builds: BTreeMap::new(),
            pancake: pancake::History::default(),
            unobserved_builds: 0,
            sequence: 0,
            last_hash: "0".repeat(64),
            max_pending,
            bytes: 0,
            healthy: true,
        };
        let mut offset = 0;
        while offset < bytes.len() {
            let Some(end) = bytes[offset..].iter().position(|b| *b == b'\n') else {
                journal
                    .file
                    .set_len(offset as u64)
                    .and_then(|_| journal.file.sync_all())
                    .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
                break;
            };
            let line = &bytes[offset..offset + end];
            if line.len() > MAX_ENTRY_BYTES + MAX_ANCESTRY_BYTES {
                return Err(err("RECEIPT_JOURNAL_LIMIT"));
            }
            let entry: Entry<StoredReceipt> =
                serde_json::from_slice(line).map_err(|_| err("RECEIPT_JOURNAL_CORRUPT"))?;
            let limit = match &entry.receipt {
                StoredReceipt::Solana(r) => r.entry_limit()?,
                _ => MAX_ENTRY_BYTES,
            };
            if line.len() > limit {
                return Err(err("RECEIPT_JOURNAL_LIMIT"));
            }
            if entry.sequence != journal.sequence + 1
                || entry.previous_hash != journal.last_hash
                || entry.entry_hash
                    != hash(&json!([entry.sequence, entry.previous_hash, entry.receipt]))?
            {
                return Err(err("RECEIPT_JOURNAL_CORRUPT"));
            }
            match entry.receipt {
                StoredReceipt::Solana(r) => {
                    journal.validate(&r)?;
                    journal.records.insert(r.signature.clone(), *r);
                }
                StoredReceipt::Base(r) => journal.restore_base(r)?,
                StoredReceipt::Lfj(r) => journal.restore_lfj(r)?,
                StoredReceipt::LfjBranch(r) => journal.restore_lfj_branch(r)?,
                StoredReceipt::LfjExternal(r) => journal.restore_lfj_external(r)?,
                StoredReceipt::SignedBuild(r) => journal.restore_signed_build(r)?,
                StoredReceipt::Pancake(r) => journal.pancake.restore(r)?,
            }
            if journal.record_count() > MAX_RECORDS {
                return Err(err("RECEIPT_JOURNAL_LIMIT"));
            }
            journal.sequence = entry.sequence;
            journal.last_hash = entry.entry_hash;
            offset += end + 1;
        }
        journal.bytes = offset as u64;
        journal
            .file
            .seek(SeekFrom::End(0))
            .map_err(|_| err("RECEIPT_JOURNAL_UNAVAILABLE"))?;
        Ok(journal)
    }
    fn validate(&self, r: &Receipt) -> Result<()> {
        let review = r
            .fee_preflight
            .as_ref()
            .and_then(|fee| fee.get("finalizedBlockReview"));
        if !matches!(r.schema_version, 1..=5)
            || (r.schema_version >= 3) != review.is_some()
            || (r.schema_version == 1
                && r.fee_preflight
                    .as_ref()
                    .is_some_and(|fee| fee.get("signedSimulation").is_some()))
            || r.signature.len() > 88
            || !bs58::decode(&r.signature)
                .into_vec()
                .is_ok_and(|v| v.len() == 64)
            || r.signed_transaction.len() > 1644
            || r.updated_at_ms < r.created_at_ms
        {
            return Err(err("RECEIPT_JOURNAL_CORRUPT"));
        }
        if matches!(r.state, State::Finalized | State::Failed)
            && review.is_some_and(|v| !v["witnessFingerprint"].is_null())
            && r.witness.as_ref().and_then(|w| w.get("block")).is_none()
        {
            return Err(err("RECEIPT_WITNESS_INVALID"));
        }
        r.validate_expiry()?;
        if let Some(witness) = &r.witness {
            let primary = witness["primaryFingerprint"].as_str().unwrap_or_default();
            let secondary = witness["witnessFingerprint"].as_str().unwrap_or_default();
            let expected = match witness.get("block") {
                Some(block) => r.block_witness_for(primary, secondary, block)?,
                None if r.schema_version >= 4 => return Err(err("RECEIPT_WITNESS_INVALID")),
                None => r.witness_for(primary, secondary)?,
            };
            if witness != &expected {
                return Err(err("RECEIPT_WITNESS_INVALID"));
            }
        }
        let old = self.records.get(&r.signature);
        r.validate_local_skip(old)?;
        if r.schema_version == 5 {
            settlement::validate(r)?;
            failure::validate(r)?;
            // Dispatch is a single event. A refresh may observe a previously
            // unknown signature, but cannot rewind it and dispatch again.
            let send_result = r.state == State::Submitted
                || (r.state == State::Unknown && r.unobserved_height().is_none());
            if (r.state == State::Submitting && old.is_some())
                || (send_result && !old.is_some_and(|prior| prior.state == State::Submitting))
            {
                return Err(err("RECEIPT_TRANSITION_INVALID"));
            }
            // A paired observer rejects a mismatch before appending. Never
            // accept a single-source terminal mismatch during replay either.
            if r.state == State::SettlementMismatch
                && (review.is_some_and(|v| !v["witnessFingerprint"].is_null())
                    || r.preparation["rpcSourceSelection"]["configuredSources"]
                        .as_u64()
                        .is_some_and(|n| n > 1)
                    || old.is_some_and(|prior| prior.expiry_review().is_some()))
            {
                return Err(err("RECEIPT_WITNESS_INVALID"));
            }
        }
        if let Some(old) = old {
            if old.identity()? != r.identity()?
                || r.updated_at_ms < old.updated_at_ms
                || (old.expiry_review().is_some()
                    && (r.state == State::Unknown
                        || (r.state == State::Expired && r.error != old.error)))
            {
                return Err(err("RECEIPT_TRANSITION_INVALID"));
            }
            if !old.state.refreshable() {
                // A second source may corroborate a legacy result, never rewrite it.
                let mut allowed = old.clone();
                allowed.updated_at_ms = r.updated_at_ms;
                // Both proofs have passed digest validation. Only the original
                // ordered pair may add block evidence to a v1 observation.
                let adds_block =
                    old.witness
                        .as_ref()
                        .zip(r.witness.as_ref())
                        .is_some_and(|(before, after)| {
                            before.get("block").is_none()
                                && after.get("block").is_some()
                                && before["primaryFingerprint"] == after["primaryFingerprint"]
                                && before["witnessFingerprint"] == after["witnessFingerprint"]
                        });
                if allowed.witness.is_none() || adds_block {
                    allowed.witness = r.witness.clone();
                }
                if &allowed != r {
                    return Err(err("RECEIPT_TRANSITION_INVALID"));
                }
            }
        } else {
            if r.state != State::Submitting {
                return Err(err("RECEIPT_TRANSITION_INVALID"));
            }
            // Updates must preserve the complete intent identity above. Verify
            // the signed bytes just once, including when restoring a journal.
            if r.schema_version >= 2 {
                signed_solana::validate(r)?;
            }
        }
        Ok(())
    }
    pub fn get(&self, signature: &str) -> Option<Receipt> {
        self.records.get(signature).cloned()
    }
    pub(crate) fn require_healthy(&self) -> Result<()> {
        if !self.healthy {
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        Ok(())
    }
    pub(crate) fn solana_page(
        &self,
        chain: &str,
        genesis: &str,
        after: Option<&str>,
        limit: usize,
        active_only: bool,
    ) -> (Vec<Receipt>, bool) {
        use std::ops::Bound::{Excluded, Unbounded};
        let mut rows = self
            .records
            .range::<str, _>((after.map_or(Unbounded, Excluded), Unbounded))
            .map(|(_, r)| r)
            .filter(|r| {
                r.context.chain_key == chain
                    && r.genesis_hash == genesis
                    && (!active_only || r.state.refreshable())
            });
        let page = rows.by_ref().take(limit).cloned().collect();
        (page, rows.next().is_some())
    }
    // RPC work runs outside the journal lock. Compare the entire snapshot,
    // since competing observations can share the same millisecond and state.
    pub(crate) fn update_solana_if_current(
        &mut self,
        prior: &Receipt,
        mut next: Receipt,
    ) -> Result<Receipt> {
        self.require_healthy()?;
        let current = self
            .records
            .get(&prior.signature)
            .ok_or_else(|| err("RECEIPT_NOT_FOUND"))?;
        if prior.signature != next.signature {
            return Err(err("RECEIPT_TRANSACTION_MISMATCH"));
        }
        if current != prior {
            let identity = current.identity()?;
            if prior.identity()? != identity || next.identity()? != identity {
                return Err(err("RECEIPT_TRANSACTION_MISMATCH"));
            }
            return Ok(current.clone());
        }
        // Keep the first valid paired proof throughout this expiry, even
        // if a later RPC response reports a lower height or context slot.
        if current.same_expiry_sources(&next) && current.error != next.error {
            next.validate_expiry()?;
            next.error = current.error.clone();
        }
        self.validate(&next)?;
        // Polling without a signature must not fill the journal before expiry.
        // After expiry a single-source height regression remains observable.
        let mut comparable = current.clone();
        comparable.updated_at_ms = next.updated_at_ms;
        if let (Some(before), Some(after), Some(error)) = (
            current.unobserved_height(),
            next.unobserved_height(),
            &mut comparable.error,
        ) {
            if current.state == State::Unknown || after > before {
                error["height"] = json!(after);
            }
        }
        if comparable == next {
            return Ok(current.clone());
        }
        self.persist_solana(next.clone())?;
        Ok(next)
    }
    pub fn reserve(&mut self, receipt: Receipt) -> Result<(Receipt, bool)> {
        if let Some(existing) = self.records.get(&receipt.signature) {
            if receipt.evidence_hash != existing.evidence_hash {
                return Err(err("INDEPENDENT_SIMULATION_REQUIRED"));
            }
            let mut incoming = receipt.clone();
            incoming.created_at_ms = existing.created_at_ms;
            // Concurrent repeat preflights can observe newer slots/timestamps.
            // Keep the original durable intent's witness for the same transaction.
            incoming.fee_preflight = existing.fee_preflight.clone();
            if existing.identity()? != incoming.identity()? {
                return Err(err("RECEIPT_TRANSACTION_MISMATCH"));
            }
            return Ok((existing.clone(), false));
        }
        if self.record_count() >= MAX_RECORDS
            || self
                .records
                .values()
                .filter(|r| r.occupies_pending())
                .count()
                >= self.max_pending
        {
            return Err(err("SUBMISSION_BUSY"));
        }
        self.update(receipt.clone())?;
        Ok((receipt, true))
    }

    // Do not release the journal lock between the fsync and the decision.
    // A concurrent refresh must not replace the reservation in this interval.
    pub(super) fn reserve_for_send(
        &mut self,
        receipt: Receipt,
        view_current: impl FnOnce() -> bool,
    ) -> Result<(Receipt, bool)> {
        let (mut receipt, reserved) = self.reserve(receipt)?;
        if !reserved {
            return Ok((receipt, false));
        }
        let valid = view_current();
        let now = crate::now_ms();
        let reason = if now >= receipt.context.deadline_ms {
            "QUOTE_EXPIRED"
        } else if !valid {
            "QUOTE_STATE_CHANGED"
        } else {
            return Ok((receipt, true));
        };
        receipt.updated_at_ms = now.max(receipt.created_at_ms);
        receipt.state = State::Unknown;
        receipt.local_send_skipped = Some(reason.into());
        receipt.error = Some(json!({"code":"TRANSACTION_LOCAL_SEND_SKIPPED","reason":reason}));
        self.update(receipt.clone())?;
        Ok((receipt, false))
    }
    pub fn update(&mut self, receipt: Receipt) -> Result<()> {
        self.validate(&receipt)?;
        self.persist_solana(receipt)
    }
    fn persist_solana(&mut self, receipt: Receipt) -> Result<()> {
        if receipt.missing_expiry_review() {
            return Err(err("RECEIPT_WITNESS_INVALID"));
        }
        self.append_with_limit(&receipt, receipt.entry_limit()?, Some(&receipt))?;
        self.records.insert(receipt.signature.clone(), receipt);
        Ok(())
    }
    fn append(&mut self, receipt: &impl Serialize) -> Result<()> {
        self.append_with_limit(receipt, MAX_ENTRY_BYTES, None)
    }
    fn append_with_limit(
        &mut self,
        receipt: &impl Serialize,
        limit: usize,
        solana: Option<&Receipt>,
    ) -> Result<()> {
        self.require_healthy()?;
        let sequence = self
            .sequence
            .checked_add(1)
            .ok_or_else(|| err("RECEIPT_JOURNAL_LIMIT"))?;
        let digest = hash(&json!([sequence, self.last_hash, receipt]))?;
        let entry = Entry {
            sequence,
            previous_hash: self.last_hash.clone(),
            receipt,
            entry_hash: digest.clone(),
        };
        let mut bytes = serde_json::to_vec(&entry).map_err(|_| err("RECEIPT_JOURNAL_CORRUPT"))?;
        bytes.push(b'\n');
        if bytes.len() > limit {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        self.check_append_capacity(bytes.len() as u64, solana)?;
        if self
            .file
            .write_all(&bytes)
            .and_then(|_| self.file.sync_all())
            .is_err()
        {
            self.healthy = false;
            return Err(err("RECEIPT_JOURNAL_UNAVAILABLE"));
        }
        self.sequence = sequence;
        self.last_hash = digest;
        self.bytes += bytes.len() as u64;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn receipt() -> Receipt {
        Receipt {
            schema_version: 1,
            signature: bs58::encode([7u8; 64]).into_string(),
            transaction_sha256: "a".repeat(64),
            signed_transaction: "wire".into(),
            context: Context {
                chain_key: "solana:mainnet-beta".into(),
                caller: "caller".into(),
                recipient: "recipient".into(),
                sell_token: "a".into(),
                buy_token: "b".into(),
                slippage_bps: 50,
                deadline_ms: 100,
            },
            genesis_hash: "chain".into(),
            quote_id: "quote".into(),
            preparation: json!({"preparationHash":"p"}),
            evidence_hash: "e".into(),
            fee_preflight: None,
            local_send_skipped: None,
            state: State::Submitting,
            created_at_ms: 1,
            updated_at_ms: 1,
            confirmation_status: None,
            slot: None,
            settlement: None,
            failure_fee: None,
            witness: None,
            error: None,
        }
    }
    #[test]
    fn solana_terminal_backfill_survives_restart_and_rejects_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let primary = "a".repeat(64);
        let other = "b".repeat(64);
        let mut intent = receipt();
        intent.preparation["rpcSourceSelection"] = json!({
            "policy":"ONE_ENDPOINT_PER_ATTEMPT","selectedSourceFingerprint":primary
        });
        let terminal = Receipt {
            state: State::Finalized,
            slot: Some(71),
            confirmation_status: Some("finalized".into()),
            settlement: Some(
                json!({"verified":true,"transactionSha256":intent.transaction_sha256,
                "actualOutput":"600"}),
            ),
            ..intent.clone()
        };
        let mut journal = Journal::open(&path, 1).unwrap();
        journal.reserve(intent.clone()).unwrap();
        journal.update(terminal.clone()).unwrap();
        drop(journal);
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("\"witness\""));
        let mut journal = Journal::open(&path, 1).unwrap();
        assert!(intent.witness_for(&primary, &other).is_err());
        assert!(terminal.witness_for(&primary, &primary).is_err());
        assert!(terminal.witness_for(&other, &primary).is_err());
        assert!(terminal.witness_for(&primary, "invalid").is_err());
        let paired = Receipt {
            witness: Some(terminal.witness_for(&primary, &other).unwrap()),
            updated_at_ms: 2,
            ..terminal.clone()
        };
        let mut rewrite = paired.clone();
        rewrite.settlement.as_mut().unwrap()["actualOutput"] = json!("601");
        assert_eq!(
            journal.update(rewrite.clone()).unwrap_err().0,
            "RECEIPT_WITNESS_INVALID"
        );
        rewrite.witness = Some(rewrite.witness_for(&primary, &other).unwrap());
        assert_eq!(
            journal.update(rewrite).unwrap_err().0,
            "RECEIPT_TRANSITION_INVALID"
        );
        journal
            .update_solana_if_current(&terminal, paired.clone())
            .unwrap();
        let mut competing = paired.clone();
        competing.witness = Some(terminal.witness_for(&primary, &"c".repeat(64)).unwrap());
        assert_eq!(
            journal
                .update_solana_if_current(&terminal, competing.clone())
                .unwrap(),
            paired
        );
        assert!(journal.update(competing).is_err());
        assert!(journal
            .update(Receipt {
                witness: None,
                ..paired.clone()
            })
            .is_err());
        assert_eq!(journal.sequence, 3);
        drop(journal);
        let restored = Journal::open(&path, 1)
            .unwrap()
            .get(&intent.signature)
            .unwrap();
        assert_eq!(restored, paired);
        assert_eq!(restored.public()["witness"]["witnessFingerprint"], other);

        // Even a recomputed outer digest must not make a forged witness valid.
        let mut raw = std::fs::read_to_string(&path).unwrap();
        let last = raw.lines().last().unwrap();
        let mut entry: Entry<Receipt> = serde_json::from_str(last).unwrap();
        entry.receipt.witness.as_mut().unwrap()["slot"] = json!(72);
        entry.entry_hash =
            hash(&json!([entry.sequence, entry.previous_hash, entry.receipt])).unwrap();
        raw.truncate(raw.len() - last.len() - 1);
        raw.push_str(&serde_json::to_string(&entry).unwrap());
        raw.push('\n');
        std::fs::write(&path, raw).unwrap();
        assert!(matches!(Journal::open(&path, 1), Err(e) if e.0 == "RECEIPT_WITNESS_INVALID"));
    }
    #[test]
    fn solana_block_witness_survives_restart_and_seals_signature_position() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let (primary, other) = ("a".repeat(64), "b".repeat(64));
        let intent = receipt();
        let mut terminal = Receipt {
            state: State::Finalized,
            slot: Some(71),
            confirmation_status: Some("finalized".into()),
            settlement: Some(
                json!({"verified":true,"transactionSha256":intent.transaction_sha256}),
            ),
            ..intent.clone()
        };
        let mut block = json!({
            "blockhash":bs58::encode([1u8; 32]).into_string(),
            "previousBlockhash":bs58::encode([2u8; 32]).into_string(),
            "parentSlot":68,"signatureIndex":1,"signatureCount":3,
            "signaturesHash":hash(&["a","b","c"]).unwrap()
        });
        for (field, value) in [
            ("blockhash", json!("1".repeat(32))),
            ("previousBlockhash", block["blockhash"].clone()),
            ("parentSlot", json!(71)),
            ("signatureIndex", json!(3)),
            ("signatureCount", json!(MAX_BLOCK_SIGNATURES + 1)),
            ("signaturesHash", json!("invalid")),
            ("extra", Value::Null),
        ] {
            let mut bad = block.clone();
            bad[field] = value;
            assert!(terminal.block_witness_for(&primary, &other, &bad).is_err());
        }
        terminal.witness = Some(
            terminal
                .block_witness_for(&primary, &other, &block)
                .unwrap(),
        );
        let mut journal = Journal::open(&path, 1).unwrap();
        journal.reserve(intent).unwrap();
        let legacy = Receipt {
            witness: Some(terminal.witness_for(&primary, &other).unwrap()),
            ..terminal.clone()
        };
        journal.update(legacy.clone()).unwrap();
        for (first, second) in [(&other, &primary), (&primary, &"c".repeat(64))] {
            let mut replacement = terminal.clone();
            replacement.witness = Some(terminal.block_witness_for(first, second, &block).unwrap());
            assert_eq!(
                journal.update(replacement).unwrap_err().0,
                "RECEIPT_TRANSITION_INVALID"
            );
        }
        let mut changed = terminal.clone();
        changed.settlement.as_mut().unwrap()["actualOutput"] = json!("601");
        changed.witness = Some(changed.block_witness_for(&primary, &other, &block).unwrap());
        assert_eq!(
            journal.update(changed).unwrap_err().0,
            "RECEIPT_TRANSITION_INVALID"
        );
        journal.update(terminal.clone()).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        assert_eq!(journal.get(&terminal.signature).unwrap(), terminal);
        assert_eq!(
            journal.update(legacy).unwrap_err().0,
            "RECEIPT_TRANSITION_INVALID"
        );
        block["signatureIndex"] = json!(0);
        terminal.witness.as_mut().unwrap()["block"] = block.clone();
        assert_eq!(
            journal.update(terminal.clone()).unwrap_err().0,
            "RECEIPT_WITNESS_INVALID"
        );
        terminal.witness = Some(
            terminal
                .block_witness_for(&primary, &other, &block)
                .unwrap(),
        );
        assert_eq!(
            journal.update(terminal).unwrap_err().0,
            "RECEIPT_TRANSITION_INVALID"
        );
    }
    #[test]
    fn solana_failed_witness_binds_fee_and_rollback() {
        let intent = receipt();
        let detail = json!({"InstructionError":[0,"InvalidArgument"]});
        let mut failed = Receipt {
            state: State::Failed,
            slot: Some(55),
            confirmation_status: Some("finalized".into()),
            error: Some(json!({"code":"ONCHAIN_TRANSACTION_FAILED","detail":detail})),
            failure_fee: Some(json!({
                "signature":intent.signature, "slot":55, "transactionSha256":intent.transaction_sha256,
                "observedNativeRollbackMatched":true, "observedTokenRollbackMatched":true,
                "settlementApplied":false, "onchainError":detail, "networkFeeNative":"5000"
            })),
            ..intent
        };
        let proof = |row: &Receipt| row.witness_for(&"d".repeat(64), &"e".repeat(64));
        let original = proof(&failed).unwrap();
        failed.failure_fee.as_mut().unwrap()["networkFeeNative"] = json!("5001");
        assert_ne!(proof(&failed).unwrap(), original);
        failed.failure_fee.as_mut().unwrap()["observedTokenRollbackMatched"] = json!(false);
        assert!(proof(&failed).is_err());
    }
    #[test]
    fn solana_pages_seek_by_signature_within_chain_and_genesis_after_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 8).unwrap();
        let mut rows: Vec<_> = (1u8..=8)
            .map(|byte| Receipt {
                signature: bs58::encode([byte; 64]).into_string(),
                ..receipt()
            })
            .collect();
        rows.sort_by(|a, b| a.signature.cmp(&b.signature));
        rows[1].context.chain_key = "solana:devnet".into();
        rows[6].genesis_hash = "other".into();
        rows[2].state = State::Finalized;
        rows[3].state = State::Expired;
        rows[4].state = State::Failed;
        rows[5].state = State::Confirmed;
        rows[7].state = State::SettlementMismatch;
        for row in rows.iter().rev() {
            let intent = Receipt {
                state: State::Submitting,
                ..row.clone()
            };
            journal.reserve(intent.clone()).unwrap();
            if row != &intent {
                journal
                    .update_solana_if_current(&intent, row.clone())
                    .unwrap();
            }
        }
        drop(journal);
        let journal = Journal::open(&path, 8).unwrap();
        let page = |cursor: Option<usize>, limit, active| {
            journal.solana_page(
                "solana:mainnet-beta",
                "chain",
                cursor.map(|i| rows[i].signature.as_str()),
                limit,
                active,
            )
        };
        assert_eq!(
            page(None, 2, true),
            (vec![rows[0].clone(), rows[3].clone()], true)
        );
        assert_eq!(page(Some(3), 1, true), (vec![rows[5].clone()], false));
        assert_eq!(page(Some(5), 2, true), (vec![], false));
        assert_eq!(
            page(Some(1), 5, false),
            (
                rows[2..6].iter().chain(&rows[7..]).cloned().collect(),
                false
            )
        );
    }
    #[test]
    fn solana_late_submit_and_same_millisecond_refresh_preserve_the_winner() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 2).unwrap();
        let intent = receipt();
        let write = |j: &mut Journal, old: &Receipt, new: &Receipt| {
            j.update_solana_if_current(old, new.clone())
        };
        let first = Receipt {
            state: State::Confirmed,
            slot: Some(40),
            ..intent.clone()
        };
        assert_eq!(
            write(&mut journal, &intent, &first).unwrap_err().0,
            "RECEIPT_NOT_FOUND"
        );
        journal.reserve(intent.clone()).unwrap();
        write(&mut journal, &intent, &first).unwrap();
        let winner = Receipt {
            slot: Some(41),
            ..first.clone()
        };
        write(&mut journal, &first, &winner).unwrap();
        let sequence = journal.sequence;
        let late = Receipt {
            state: State::Submitted,
            updated_at_ms: 2,
            ..intent.clone()
        };
        assert_eq!(write(&mut journal, &intent, &late).unwrap(), winner);
        let stale = Receipt {
            state: State::Unknown,
            updated_at_ms: 3,
            ..intent.clone()
        };
        assert_eq!(write(&mut journal, &first, &stale).unwrap(), winner);
        let mut wrong = winner.clone();
        wrong.quote_id = "other".into();
        assert!(write(&mut journal, &winner, &wrong).is_err());
        assert!(write(&mut journal, &wrong, &wrong).is_err());
        wrong.signature = bs58::encode([1u8; 64]).into_string();
        wrong.state = State::Submitting;
        assert!(write(&mut journal, &winner, &wrong).is_err());
        assert_eq!(journal.sequence, sequence);
        drop(journal);
        let journal = Journal::open(&path, 2).unwrap();
        assert_eq!(journal.get(&intent.signature).unwrap(), winner);
    }
    #[test]
    fn solana_repeated_observations_only_append_changes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 2).unwrap();
        let mut intent = receipt();
        intent.preparation["lastValidBlockHeight"] = json!(40);
        journal.reserve(intent.clone()).unwrap();
        let expired = Receipt {
            state: State::Expired,
            updated_at_ms: 5,
            error: Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":42})),
            ..intent.clone()
        };
        journal
            .update_solana_if_current(&intent, expired.clone())
            .unwrap();
        let size = std::fs::metadata(&path).unwrap().len();
        let sequence = journal.sequence;
        let observe = |updated_at_ms| Receipt {
            updated_at_ms,
            ..expired.clone()
        };
        assert!(journal
            .update_solana_if_current(&expired, observe(4))
            .is_err());
        for (time, height) in [(5, 42), (6, 42), (7, 43), (8, 1000)] {
            let mut repeated = observe(time);
            repeated.error.as_mut().unwrap()["height"] = json!(height);
            assert_eq!(
                journal
                    .update_solana_if_current(&expired, repeated)
                    .unwrap(),
                expired
            );
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        assert_eq!(journal.sequence, sequence);
        let mut changed = observe(9);
        changed.error.as_mut().unwrap()["height"] = json!(41);
        assert_eq!(
            journal
                .update_solana_if_current(&expired, changed.clone())
                .unwrap(),
            changed
        );
        assert_eq!(journal.sequence, sequence + 1);
        let mut found = observe(10);
        found.state = State::Processed;
        found.error = None;
        found.slot = Some(50);
        assert_eq!(
            journal
                .update_solana_if_current(&changed, found.clone())
                .unwrap(),
            found
        );
        assert_eq!(journal.sequence, sequence + 2);
        drop(journal);
        let journal = Journal::open(&path, 2).unwrap();
        assert_eq!(journal.get(&intent.signature).unwrap(), found);
    }
    #[test]
    fn receipt_send_intent_is_durable_exclusive_and_restored_without_resend() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 2).unwrap();
        let value = receipt();
        assert!(journal.reserve(value.clone()).unwrap().1);
        assert!(!journal.reserve(value.clone()).unwrap().1);
        assert!(Journal::open(&path, 2).is_err());
        drop(journal);
        let journal = Journal::open(&path, 2).unwrap();
        assert_eq!(
            journal.get(&value.signature).unwrap().state,
            State::Submitting
        );
    }
    #[test]
    fn receipt_journal_recovers_incomplete_tail_and_rejects_complete_corruption() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        {
            let mut journal = Journal::open(&path, 2).unwrap();
            journal.reserve(receipt()).unwrap();
        }
        let size = std::fs::metadata(&path).unwrap().len();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{partial")
            .unwrap();
        {
            let j = Journal::open(&path, 2).unwrap();
            assert_eq!(j.records.len(), 1);
        }
        assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        let mut raw = std::fs::read(&path).unwrap();
        raw[20] ^= 1;
        std::fs::write(&path, raw).unwrap();
        assert!(Journal::open(&path, 2).is_err());
    }
    #[test]
    fn fee_preflight_is_immutable_durable_and_old_v1_journals_remain_readable() {
        let dir = tempfile::tempdir().unwrap();
        let legacy_path = dir.path().join("legacy");
        let old = receipt();
        let wire = serde_json::to_value(&old).unwrap();
        assert!(wire.get("feePreflight").is_none());
        assert!(wire.get("failureFee").is_none());
        let legacy_identity = hash(&json!({"schemaVersion":old.schema_version,"signature":old.signature,"transactionSha256":old.transaction_sha256,"signedTransaction":old.signed_transaction,"context":old.context,"genesisHash":old.genesis_hash,"quoteId":old.quote_id,"preparation":old.preparation,"evidenceHash":old.evidence_hash,"createdAtMs":old.created_at_ms})).unwrap();
        assert_eq!(old.identity().unwrap(), legacy_identity);
        let previous = "0".repeat(64);
        // Construct the original v1 record independently, with no new field.
        let digest = hash(&json!([1, previous, wire])).unwrap();
        std::fs::write(
            &legacy_path,
            format!(
                "{}\n",
                json!({"sequence":1,"previousHash":previous,"receipt":wire,"entryHash":digest})
            ),
        )
        .unwrap();
        let mut journal = Journal::open(&legacy_path, 2).unwrap();
        let mut loaded = journal.get(&old.signature).unwrap();
        assert!(loaded.fee_preflight.is_none());
        loaded.state = State::Submitted;
        journal.update(loaded).unwrap();
        drop(journal);
        assert_eq!(
            Journal::open(&legacy_path, 2)
                .unwrap()
                .get(&old.signature)
                .unwrap()
                .state,
            State::Submitted
        );

        let path = dir.path().join("new");
        let mut value = old;
        value.fee_preflight =
            Some(json!({"minimumSendContextSlot":42,"feeMessageSha256":"message"}));
        let mut journal = Journal::open(&path, 2).unwrap();
        journal.reserve(value.clone()).unwrap();
        let mut repeated = value.clone();
        repeated.fee_preflight.as_mut().unwrap()["minimumSendContextSlot"] = 43.into();
        let (existing, reserved) = journal.reserve(repeated.clone()).unwrap();
        assert!(!reserved);
        assert_eq!(existing.fee_preflight, value.fee_preflight);
        repeated.evidence_hash = "changed".into();
        assert!(journal.reserve(repeated).is_err());
        let mut changed = value.clone();
        changed.fee_preflight.as_mut().unwrap()["minimumSendContextSlot"] = 41.into();
        assert!(journal.update(changed).is_err());
        let mut removed = value.clone();
        removed.fee_preflight = None;
        assert!(journal.update(removed).is_err());
        value.state = State::Submitted;
        journal.update(value.clone()).unwrap();
        drop(journal);
        let restored = Journal::open(&path, 2)
            .unwrap()
            .get(&value.signature)
            .unwrap();
        assert_eq!(restored.fee_preflight, value.fee_preflight);
        assert_eq!(
            restored.public()["feePreflight"],
            value.fee_preflight.unwrap()
        );
    }
    #[test]
    fn failed_fee_observation_is_durable_result_and_entry_hash_protected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 2).unwrap();
        let mut value = receipt();
        let identity = value.identity().unwrap();
        journal.reserve(value.clone()).unwrap();
        value.state = State::Failed;
        value.failure_fee = Some(json!({"networkFeeNative":"5000"}));
        assert_eq!(value.identity().unwrap(), identity);
        journal.update(value.clone()).unwrap();
        drop(journal);
        let journal = Journal::open(&path, 2).unwrap();
        assert_eq!(
            journal.get(&value.signature).unwrap().failure_fee,
            value.failure_fee
        );
        drop(journal);
        let raw = std::fs::read_to_string(&path)
            .unwrap()
            .replace("5000", "5001");
        std::fs::write(&path, raw).unwrap();
        assert!(Journal::open(&path, 2).is_err());
    }

    fn base_observation(plan: &str) -> (Value, Value) {
        let (mut binding, mut obs) = base_split_observation();
        binding["plan_hash"] = hash(&plan).unwrap().into();
        binding["binding_hash"] = "".into();
        binding["binding_hash"] = hash(&("base-v3-split/1", &binding)).unwrap().into();
        obs["bindingHash"] = binding["binding_hash"].clone();
        (binding, obs)
    }

    fn base_absent(binding: Value) -> (Value, Value) {
        let obs = json!({"chainKey":"evm:8453","genesisHash":format!("0x{}", "aa".repeat(32)),
            "transactionHash":format!("0x{}", "bb".repeat(32)), "bindingHash":binding["binding_hash"],
            "authority":"NODE_OBSERVATION","bindingSource":"CALLER_SUPPLIED","quoteVerified":false,
            "finalized":false,"submitted":false,"broadcast":false,"verified":false,
            "blockHash":null,"blockNumber":null,"transactionIndex":null,
            "status":"NOT_OBSERVED","settlement":null});
        (binding, obs)
    }

    fn lfj_observation(prior: &Value) -> (Value, Value) {
        // Same transaction hash as Base, but an independently committed
        // WAVAX -> USDC ExactIn call. The production binding decoder runs
        // both when recording and on restart.
        let selector = alloy_primitives::keccak256(
            b"execute(bool,bool,address,address,uint256,uint256,uint256)",
        );
        let mut data = format!("0x{}", hex::encode(&selector[..4]));
        for word in [0u64, 1, 101, 102, 100_000_000_000_000, 130, 1_800_000_000] {
            data.push_str(&format!("{word:064x}"));
        }
        let payer = format!("0x{:040x}", 101);
        let target = format!("0x{:040x}", 103);
        let mut binding = json!({
            "transaction":{"chain_key":"evm:43114","from":payer,"to":target,"value":"0","data":data},
            "executor":{"target":target,"code_sha256":"a".repeat(64)},
            "allowance":{"owner":payer,"spender":target,"amount":"100000000000000",
                "token":"0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7"},
            "pool_state_hashes":{"0xd446eb1660f766d533beceef890df7a69d26f7d1":"b".repeat(64)},
            "min_output":"130","max_input":"100000000000000","expected_output":"134",
            "output_surplus":"0","exact_out":false,"plan_hash":"c".repeat(64),"binding_hash":""
        });
        binding["binding_hash"] = hash(&("lfj-single/1", &binding)).unwrap().into();
        let id = binding["binding_hash"].as_str().unwrap();
        let mut absent = prior.clone();
        absent["chainKey"] = json!("evm:43114");
        absent["genesisHash"] = json!(format!("0x{}", "12".repeat(32)));
        absent["bindingHash"] = json!(id);
        absent["balancesVerified"] = json!(false);
        (binding, absent)
    }

    fn base_split_observation() -> (Value, Value) {
        let selector = alloy_primitives::keccak256(
            b"execute(bool,bool,bool,address,address,uint256,uint256,uint256,uint256)",
        );
        let mut data = format!("0x{}", hex::encode(&selector[..4]));
        for word in [0u64, 1, 0, 101, 102, 50, 60, 130, 1_800_000_000] {
            data.push_str(&format!("{word:064x}"));
        }
        let payer = format!("0x{:040x}", 101);
        let target = format!("0x{:040x}", 103);
        let mut binding = json!({
            "transaction":{"chain_key":"evm:8453","from":payer,"to":target,"value":"0","data":data},
            "executor":{"target":target,"code_sha256":"a".repeat(64)},
            "allowance":{"owner":payer,"spender":target,"amount":"110",
                "token":"0x4200000000000000000000000000000000000006"},
            "pool_state_hashes":{"0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59":"b".repeat(64),
                "0xd0b53d9277642d899df5c87a3966a349a798f224":"c".repeat(64)},
            "min_output":"130","max_input":"110","exact_out":false,
            "plan_hash":"d".repeat(64),"binding_hash":""
        });
        binding["binding_hash"] = hash(&("base-v3-split/1", &binding)).unwrap().into();
        base_absent(binding)
    }

    fn slipstream_observation() -> (Value, Value) {
        let (mut binding, _) = base_split_observation();
        let selector = alloy_primitives::keccak256(
            b"executeSlipstream(bool,bool,address,address,uint256,uint256,uint256)",
        );
        let mut data = format!("0x{}", hex::encode(&selector[..4]));
        for word in [0u64, 1, 101, 102, 110, 130, 1_800_000_000] {
            data.push_str(&format!("{word:064x}"));
        }
        binding["transaction"]["data"] = data.into();
        binding["pool_state_hashes"]
            .as_object_mut()
            .unwrap()
            .remove("0xd0b53d9277642d899df5c87a3966a349a798f224");
        binding["binding_hash"] = "".into();
        binding["binding_hash"] = hash(&("base-slipstream/1", &binding)).unwrap().into();
        base_absent(binding)
    }

    #[test]
    fn base_slipstream_registration_and_observation_share_one_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single");
        let (binding, obs) = slipstream_observation();
        let mut journal = Journal::open(&path, 1).unwrap();
        let tx = obs["transactionHash"].as_str().unwrap();
        let genesis = obs["genesisHash"].as_str().unwrap();
        let id = obs["bindingHash"].as_str().unwrap();
        let mut invalid = binding.clone();
        invalid["binding_hash"] = "".into();
        invalid["binding_hash"] = hash(&("base-v3-split/1", &invalid)).unwrap().into();
        let mut wrong = obs.clone();
        wrong["bindingHash"] = invalid["binding_hash"].clone();
        assert!(journal.base_record(&invalid, &wrong, false, 0).is_err());
        assert!(journal
            .register_signed_build("evm:8453", genesis, tx, &"a".repeat(64), &invalid)
            .is_err());
        invalid["pool_state_hashes"] = base_split_observation().0["pool_state_hashes"].clone();
        invalid["binding_hash"] = "".into();
        invalid["binding_hash"] = hash(&("base-slipstream/1", &invalid)).unwrap().into();
        assert!(crate::evm_receipt::validate_base_binding(&invalid).is_err());
        let result = json!({
            "quoteId":"a".repeat(64),"quoteKind":"EXACT_IN","binding":binding,"bindingHash":id,
            "baseSimulation":{"status":"SUCCEEDED","spent":"110","received":"131"},
            "opFees":{"estimate":{"nonce":"9","gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"1"}},
            "signedEnvelope":{"transactionHash":tx,"signatureVerified":true,"templateMatched":true,"bindingPersisted":true}
        });
        journal
            .register_reviewed_build("evm:8453", genesis, &result)
            .unwrap();
        journal.base_record(&binding, &obs, false, 0).unwrap();
        drop(journal);
        let restored = Journal::open(&path, 1).unwrap();
        let build = restored.signed_build("evm:8453", tx).unwrap().unwrap();
        let review = build.registration_review().unwrap().unwrap();
        assert_eq!(
            review["legs"],
            json!([{"pool":"0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59","amount":"110"}])
        );
        assert_eq!(
            restored.base_load(tx, id).unwrap().unwrap().binding,
            binding
        );
    }

    #[test]
    fn signed_build_review_restarts_and_accepts_legacy_retries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review");
        let (binding, obs) = base_split_observation();
        let chain = "evm:8453";
        let genesis = obs["genesisHash"].as_str().unwrap();
        let tx = obs["transactionHash"].as_str().unwrap();
        let old_tx = format!("0x{}", "11".repeat(32));
        let quote = "a".repeat(64);
        let mut result = json!({
            "quoteId":quote,"quoteKind":"EXACT_IN","binding":binding,"bindingHash":binding["binding_hash"],
            "baseSimulation":{"status":"SUCCEEDED","spent":"110","received":"131"},
            "opFees":{"estimate":{"nonce":"9","gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"1"}},
            "signedEnvelope":{"transactionHash":tx,"signatureVerified":true,"templateMatched":true,"bindingPersisted":true}
        });
        let mut j = Journal::open(&path, 1).unwrap();
        j.register_signed_build(chain, genesis, &old_tx, &quote, &binding)
            .unwrap();
        j.register_reviewed_build(chain, genesis, &result).unwrap();
        drop(j);
        let mut j = Journal::open(&path, 1).unwrap();
        let build = j.signed_build(chain, tx).unwrap().unwrap();
        let review = build.registration_review().unwrap().unwrap();
        assert_eq!(review["legs"][0]["amount"], "50");
        assert_eq!(review["received"], "131");
        j.register_reviewed_build(chain, genesis, &result).unwrap();
        let mut altered = result.clone();
        altered["baseSimulation"]["received"] = json!("132");
        assert!(j.register_reviewed_build(chain, genesis, &altered).is_err());
        result["signedEnvelope"]["transactionHash"] = json!(old_tx);
        j.register_reviewed_build(chain, genesis, &result).unwrap();
        assert!(j
            .signed_build(chain, &old_tx)
            .unwrap()
            .unwrap()
            .registration_review()
            .unwrap()
            .is_none());
        assert_eq!(j.sequence, 2);
        // Recompute the outer journal hash to exercise the registration's own digest.
        let damaged = dir.path().join("damaged");
        let mut bad = json!(build);
        bad["preview"]["received"] = json!("132");
        Journal::open(&damaged, 1).unwrap().append(&bad).unwrap();
        assert!(Journal::open(&damaged, 1).is_err());
        for (pointer, value) in [
            ("/baseSimulation/spent", json!("109")),
            ("/baseSimulation/received", json!("129")),
            ("/opFees/estimate/maxPriorityFeePerGas", json!("8")),
            ("/opFees/estimate/gasLimit", json!("21000")),
            ("/opFees/estimate/nonce", json!("09")),
            ("/signedEnvelope/signatureVerified", json!(false)),
        ] {
            let mut invalid = result.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert!(
                j.register_reviewed_build(chain, genesis, &invalid).is_err(),
                "{pointer}"
            );
        }
    }

    #[test]
    fn signed_build_pages_seek_by_chain_and_restore_last_observation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("signed-pages");
        let mut j = Journal::open(&path, 1).unwrap();
        let (base, absent) = base_split_observation();
        let (lfj, mut pending) = lfj_observation(&absent);
        let base_genesis = absent["genesisHash"].as_str().unwrap();
        let lfj_genesis = pending["genesisHash"].as_str().unwrap().to_owned();
        let first = format!("0x{}", "11".repeat(32));
        let last = absent["transactionHash"].as_str().unwrap();
        let quote = "a".repeat(64);
        for (chain, genesis, binding) in [
            ("evm:8453", base_genesis, &base),
            ("evm:43114", lfj_genesis.as_str(), &lfj),
        ] {
            for tx in [last, &first] {
                j.register_signed_build(chain, genesis, tx, &quote, binding)
                    .unwrap();
            }
        }
        let mut included = absent.clone();
        included["status"] = json!("REVERTED");
        included["blockNumber"] = json!("0x1");
        included["transactionIndex"] = json!("0x0");
        included["blockHash"] = json!(format!("0x{}", "22".repeat(32)));
        included["settlement"] = json!({"status":"REVERTED"});
        j.base_record(&base, &included, false, 0).unwrap();
        j.base_record(&base, &absent, false, 1).unwrap();
        pending["status"] = json!("PENDING");
        pending["pending"] =
            json!({"nonce":"9","gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"1"});
        j.lfj_external_record(&lfj, &pending, false, 0).unwrap();
        drop(j);
        let j = Journal::open(&path, 1).unwrap();
        for (chain, genesis, binding, status, rev, reorg) in [
            ("evm:8453", base_genesis, &base, "NOT_OBSERVED", 2, 1),
            ("evm:43114", lfj_genesis.as_str(), &lfj, "PENDING", 1, 0),
        ] {
            let (rows, next) = j.signed_build_page(chain, genesis, None, 1).unwrap();
            assert_eq!(next.as_ref(), Some(&first));
            assert_eq!(
                json!(rows),
                json!([{
                    "transactionHash":first, "quoteId":quote, "bindingHash":binding["binding_hash"],
                    "status":"REGISTERED", "revision":0, "reorganizations":0
                }])
            );
            let (rows, next) = j
                .signed_build_page(chain, genesis, next.as_deref(), 1)
                .unwrap();
            assert!(next.is_none());
            assert_eq!(
                json!(rows),
                json!([{
                    "transactionHash":last, "quoteId":quote, "bindingHash":binding["binding_hash"],
                    "status":status, "revision":rev, "reorganizations":reorg
                }])
            );
            let (rows, next) = j.signed_build_page(chain, genesis, Some(last), 16).unwrap();
            assert!(rows.is_empty() && next.is_none());
            for (cursor, limit) in [(None, 17), (None, 0), (Some("bad"), 1), (Some(genesis), 1)] {
                assert_eq!(
                    j.signed_build_page(chain, genesis, cursor, limit)
                        .unwrap_err()
                        .0,
                    "INVALID_RECEIPT_REQUEST"
                );
            }
        }
        assert_eq!(
            j.signed_build_page("evm:8453", &lfj_genesis, Some(&first), 1)
                .unwrap_err()
                .0,
            "EVM_RPC_WRONG_GENESIS"
        );
    }

    #[test]
    fn signed_build_and_observation_share_one_slot_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let (_, prior) = base_observation("base");
        let (binding, absent) = lfj_observation(&prior);
        let tx = absent["transactionHash"].as_str().unwrap();
        let genesis = absent["genesisHash"].as_str().unwrap();
        let quote = "a".repeat(64);
        let chain = "evm:43114";
        let register =
            |j: &mut Journal| j.register_signed_build(chain, genesis, tx, &quote, &binding);
        for first in [true, false] {
            let path = dir.path().join(first.to_string());
            let mut j = Journal::open(&path, 1).unwrap();
            if first {
                register(&mut j).unwrap();
                assert_eq!(j.record_count(), 1);
                assert!(j
                    .lfj_external_load(tx, binding["binding_hash"].as_str().unwrap())
                    .unwrap()
                    .is_none());
                let mut wrong = absent.clone();
                wrong["genesisHash"] = prior["genesisHash"].clone();
                assert!(j.lfj_external_record(&binding, &wrong, false, 0).is_err());
            }
            j.lfj_external_record(&binding, &absent, false, 0).unwrap();
            assert!(j
                .register_signed_build(
                    chain,
                    prior["genesisHash"].as_str().unwrap(),
                    tx,
                    &quote,
                    &binding
                )
                .is_err());
            register(&mut j).unwrap();
            assert_eq!((j.record_count(), j.sequence), (1, 2));
            drop(j);
            let mut j = Journal::open(&path, 1).unwrap();
            register(&mut j).unwrap();
            assert!(j
                .register_signed_build(chain, genesis, tx, &"b".repeat(64), &binding)
                .is_err());
            assert_eq!(j.signed_build(chain, tx).unwrap().unwrap().quote_id, quote);
            assert_eq!((j.record_count(), j.sequence), (1, 2));
            let mut invalid = j.signed_build(chain, tx).unwrap().unwrap();
            invalid.transaction_hash = format!("0x{}", "cc".repeat(32));
            invalid.binding["min_output"] = json!("1");
            j.append(&invalid).unwrap();
            drop(j);
            assert!(matches!(Journal::open(&path, 1), Err(e) if e.0 == "RECEIPT_JOURNAL_CORRUPT"));
        }
    }

    #[test]
    fn external_lfj_allowance_upgrade_preserves_prior_evidence_and_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lfj");
        let mut j = Journal::open(&path, 1).unwrap();
        let (binding, mut result) = lfj_observation(&base_observation("base").1);
        result["pending"] = json!({"nonce":"9"});
        result["status"] = json!("PENDING");
        j.lfj_external_record(&binding, &result, true, 0).unwrap();
        j.lfj_external_record_with_allowance(&binding, &result, true, true, 1)
            .unwrap();
        drop(j);
        let mut j = Journal::open(&path, 1).unwrap();
        let old = j
            .lfj_external_load(
                result["transactionHash"].as_str().unwrap(),
                binding["binding_hash"].as_str().unwrap(),
            )
            .unwrap()
            .unwrap();
        assert!(old.check_pending && old.check_allowance);
        assert_eq!(old.revision, 2);
        assert!(j.lfj_external_record(&binding, &result, true, 2).is_err());
        result["pending"] = Value::Null;
        result["status"] = json!("SUCCESS");
        result["blockHash"] = json!(format!("0x{}", "ab".repeat(32)));
        result["receiptCommitment"] = json!({"anchorHash":result["blockHash"]});
        result["settlement"] = json!({"status":"SUCCESS","spent":"100000000000000",
            "received":"134","nonce":"9","gasUsed":"146474","effectiveGasPrice":"100000007",
            "nativeFee":"14647401025318","intermediateDelivered":"0","intermediateSpent":"0",
            "intermediateSurplus":"0","balances":{"nonceAfter":10}});
        result["stateProof"] = json!({"nonceAfter":10});
        result["tokenProof"] = json!({"tokens":{}});
        let path = dir.path().join("upgrade");
        let mut j = Journal::open(&path, 1).unwrap();
        j.lfj_external_record(&binding, &result, true, 0).unwrap();
        let a = &binding["allowance"];
        let mut allowance = json!({"token":a["token"],"owner":a["owner"],
            "spender":a["spender"],"after":"0"});
        result["tokenProof"]["allowance"] = allowance.clone();
        allowance["before"] = a["amount"].clone();
        allowance["behavior"] = json!("DECREMENTED");
        result["settlement"]["balances"]["allowance"] = allowance;
        let mut changed = result.clone();
        changed["tokenProof"]["tokens"] = json!({"changed":{}});
        assert!(j
            .lfj_external_record_with_allowance(&binding, &changed, true, true, 1)
            .is_err());
        let mut changed = result.clone();
        changed["settlement"]["balances"]["nonceAfter"] = json!(11);
        assert!(j
            .lfj_external_record_with_allowance(&binding, &changed, true, true, 1)
            .is_err());
        j.lfj_external_record_with_allowance(&binding, &result, true, true, 1)
            .unwrap();
        drop(j);
        let mut j = Journal::open(&path, 1).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let repeated = j
            .lfj_external_record_with_allowance(&binding, &result, true, true, 2)
            .unwrap();
        assert_eq!(repeated.revision, 2);
        result["tokenProof"]["allowance"]["after"] = json!("1");
        assert!(j
            .lfj_external_record_with_allowance(&binding, &result, true, true, 2)
            .is_err());
        result["settlement"]["balances"]["allowance"]["before"] = json!("100000000000001");
        result["settlement"]["balances"]["allowance"]["after"] = json!("1");
        assert!(
            matches!(j.lfj_external_record_with_allowance(&binding,&result,true,true,2),
            Err(e) if e.0 == "RECEIPT_JOURNAL_CONFLICT")
        );
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn external_lfj_reopens_with_solana_and_base_and_rejects_stale_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed");
        let mut journal = Journal::open(&path, 1).unwrap();
        let intent = receipt();
        journal.reserve(intent.clone()).unwrap();
        let (base, prior) = base_observation("base");
        journal.base_record(&base, &prior, false, 0).unwrap();
        let (binding, absent) = lfj_observation(&prior);
        let tx = prior["transactionHash"].as_str().unwrap();
        let id = binding["binding_hash"].as_str().unwrap();
        journal
            .lfj_external_record(&binding, &absent, false, 0)
            .unwrap();
        let first = journal.lfj_external_load(tx, id).unwrap().unwrap();
        let slow = journal.lfj_external_load(tx, id).unwrap().unwrap();
        assert_eq!(first.revision, slow.revision);
        let mut mined = absent.clone();
        mined["status"] = json!("SUCCESS");
        mined["blockHash"] = json!(format!("0x{}", "ab".repeat(32)));
        mined["blockNumber"] = json!("0x10");
        mined["transactionIndex"] = json!("0x0");
        mined["receiptCommitment"] = json!({"kind":"coreth","anchorHash":mined["blockHash"],
            "windowStart":"0x10","windowEnd":"0x10","anchorNumber":"0x10",
            "receiptsRoot":format!("0x{}", "cd".repeat(32))});
        mined["settlement"] = json!({"status":"SUCCESS","spent":"100000000000000",
            "received":"134","nonce":"9","gasUsed":"146474","effectiveGasPrice":"100000007",
            "nativeFee":"14647401025318","intermediateDelivered":"0","intermediateSpent":"0",
            "intermediateSurplus":"0"});
        journal
            .lfj_external_record(&binding, &mined, false, first.revision)
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(matches!(
            journal.lfj_external_record(&binding, &absent, false, slow.revision),
            Err(e) if e.0 == "RECEIPT_JOURNAL_CONFLICT"
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        drop(journal);
        let mut restored = Journal::open(&path, 1).unwrap();
        assert_eq!(
            restored.get(&intent.signature).unwrap().state,
            State::Submitting
        );
        let base_id = prior["bindingHash"].as_str().unwrap();
        assert_eq!(
            restored
                .base_load(tx, base_id)
                .unwrap()
                .unwrap()
                .observation,
            prior
        );
        let loaded = restored.lfj_external_load(tx, id).unwrap().unwrap();
        assert_eq!(loaded.binding, binding);
        assert_eq!((loaded.revision, loaded.reorganizations), (2, 0));
        assert_eq!(
            restored
                .lfj_external_record(&binding, &mined, false, 2)
                .unwrap()
                .revision,
            2
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn mixed_journal_tracks_disappearance_replacement_and_sticky_balance_check() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed");
        let mut j = Journal::open(&path, 1).unwrap();
        let mut intent = receipt();
        j.reserve(intent.clone()).unwrap();
        let (binding, missing) = base_observation("original");
        let tx = missing["transactionHash"].as_str().unwrap();
        let id = missing["bindingHash"].as_str().unwrap();
        j.base_record(&binding, &missing, false, 0).unwrap();
        let bytes = j.bytes;
        assert_eq!(
            j.base_record(&binding, &missing, false, 1)
                .unwrap()
                .revision,
            1
        );
        assert_eq!(j.bytes, bytes);
        let mut mined = missing.clone();
        mined["status"] = "SUCCESS".into();
        mined["blockNumber"] = "0x3".into();
        mined["transactionIndex"] = "0x1".into();
        mined["blockHash"] = format!("0x{}", "cc".repeat(32)).into();
        mined["settlement"] = json!({"status":"SUCCESS","spent":"100"});
        j.base_record(&binding, &mined, false, 1).unwrap();
        assert!(j.base_record(&binding, &missing, false, 1).is_err());
        let mut changed = mined.clone();
        changed["settlement"]["spent"] = "99".into();
        assert!(j.base_record(&binding, &changed, false, 2).is_err());
        mined["settlement"]["balances"] = json!({"before":"100","after":"0"});
        j.base_record(&binding, &mined, true, 2).unwrap();
        assert!(j.base_record(&binding, &missing, false, 3).is_err());
        assert_eq!(
            j.base_record(&binding, &missing, true, 3)
                .unwrap()
                .reorganizations,
            1
        );
        intent.state = State::Submitted;
        j.update(intent.clone()).unwrap();
        drop(j);
        let mut j = Journal::open(&path, 1).unwrap();
        assert_eq!(j.get(&intent.signature).unwrap().state, State::Submitted);
        let old = j.base_load(tx, id).unwrap().unwrap();
        assert!(old.check_balances);
        assert_eq!(old.observation, missing);
        assert_eq!(old.binding, binding);
        assert_eq!(old.revision, 4);
        assert_eq!(
            j.base_record(&binding, &mined, true, 4)
                .unwrap()
                .reorganizations,
            1
        );
        mined["blockHash"] = format!("0x{}", "dd".repeat(32)).into();
        mined["status"] = "REVERTED".into();
        mined["settlement"] =
            json!({"status":"REVERTED","spent":"0","balances":{"before":"100","after":"100"}});
        j.base_record(&binding, &mined, true, 5).unwrap();
        let (alt, other) = base_observation("alternate");
        j.base_record(&alt, &other, false, 0).unwrap();
        drop(j);
        let j = Journal::open(&path, 1).unwrap();
        let latest = j.base_load(tx, id).unwrap().unwrap();
        assert_eq!(latest.reorganizations, 2);
        assert_eq!(latest.revision, 6);
        assert_eq!(latest.observation, mined);
        assert_eq!(
            j.base_load(tx, other["bindingHash"].as_str().unwrap())
                .unwrap()
                .unwrap()
                .revision,
            1
        );
    }

    #[test]
    fn base_pool_upgrade_preserves_same_block_balances_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base-pools");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (binding, mut absent) = base_observation("pools");
        let mut mined = absent.clone();
        mined["status"] = "SUCCESS".into();
        mined["blockNumber"] = "0x3".into();
        mined["transactionIndex"] = "0x1".into();
        mined["blockHash"] = format!("0x{}", "cc".repeat(32)).into();
        mined["settlement"] = json!({"status":"SUCCESS","balances":{"payerNativeAfter":"44"}});
        journal.base_record(&binding, &mined, true, 0).unwrap();
        let mut audited = mined.clone();
        audited["settlement"]["balances"]["poolAudit"] = json!({"before":"5","after":"6"});
        let mut changed = audited.clone();
        changed["settlement"]["balances"]["payerNativeAfter"] = "45".into();
        for invalid in [&mined, &changed] {
            assert!(journal
                .base_record_with_pool_checks(&binding, invalid, true, true, 1)
                .is_err());
        }
        assert!(journal.base_record(&binding, &audited, true, 1).is_err());
        journal
            .base_record_with_pool_checks(&binding, &audited, true, true, 1)
            .unwrap();
        let mut altered = audited.clone();
        altered["settlement"]["balances"]["poolAudit"]["after"] = "7".into();
        assert!(journal
            .base_record_with_pool_checks(&binding, &altered, true, true, 2)
            .is_err());
        assert!(journal.base_record(&binding, &mined, true, 2).is_err());
        absent["pending"] = Value::Null;
        journal
            .base_record_with_pool_checks(&binding, &absent, true, true, 2)
            .unwrap();
        drop(journal);

        let mut journal = Journal::open(&path, 1).unwrap();
        assert!(journal.base_record(&binding, &absent, true, 3).is_err());
        let restored = journal
            .base_record_with_pool_checks(&binding, &absent, true, true, 3)
            .unwrap();
        assert!(restored.check_pool_balances && restored.check_balances && restored.check_pending);
        assert_eq!((restored.revision, restored.reorganizations), (3, 1));
        let mut forged = restored;
        forged.check_pool_balances = false;
        forged.revision += 1;
        journal.append(&forged).unwrap();
        drop(journal);
        assert!(Journal::open(&path, 1).is_err());
    }

    #[test]
    fn base_pending_terms_survive_eviction_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base-pending");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (binding, original) = base_observation("pending");
        journal.base_record(&binding, &original, false, 0).unwrap();
        let mut absent = original.clone();
        absent["pending"] = Value::Null;
        let mut pending = absent.clone();
        pending["status"] = "PENDING".into();
        pending["pending"] = json!({"nonce":"3","gasLimit":"600000",
            "maxFeePerGas":"1000000000","maxPriorityFeePerGas":"1"});
        journal.base_record(&binding, &pending, false, 1).unwrap();
        journal.base_record(&binding, &absent, false, 2).unwrap();
        drop(journal);

        let mut journal = Journal::open(&path, 1).unwrap();
        let mut changed = pending.clone();
        changed["pending"]["nonce"] = "4".into();
        for invalid in [original, changed] {
            assert_eq!(
                journal
                    .base_record(&binding, &invalid, false, 3)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CONFLICT"
            );
        }
        let mut covered = pending.clone();
        covered["witness"] = json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":true});
        assert!(journal.base_record(&binding, &covered, true, 3).is_err());
        let restored = journal.base_record(&binding, &pending, false, 3).unwrap();
        assert_eq!((restored.revision, restored.reorganizations), (4, 0));
        assert!(restored.check_pending);
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains("maxFeePerGas"));
    }

    #[test]
    fn witness_upgrade_preserves_balances_and_pins_covered_inclusion_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("witness");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (binding, mut observed) = base_observation("witness");
        let evidence = json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":true});
        observed["witness"] = evidence.clone();
        assert!(journal.base_record(&binding, &observed, true, 0).is_err());
        let mut missing = observed.clone();
        missing["witness"]["finalizedTagCoversReceipt"] = false.into();
        assert!(journal.base_record(&binding, &missing, false, 0).is_err());
        observed.as_object_mut().unwrap().remove("witness");
        observed["status"] = "REVERTED".into();
        observed["blockNumber"] = "0x5".into();
        observed["blockHash"] = format!("0x{}", "cc".repeat(32)).into();
        observed["transactionIndex"] = "0x1".into();
        observed["settlement"] = json!({"status":"REVERTED","spent":"0"});
        journal.base_record(&binding, &observed, false, 0).unwrap();
        observed["settlement"]["balances"] = json!({"payerNativeAfter":"44"});
        let single = observed.clone();
        observed["witness"] = missing["witness"].clone();
        journal.base_record(&binding, &observed, true, 1).unwrap();
        assert!(journal.base_record(&binding, &single, true, 2).is_err());
        let lagging = observed.clone();
        observed["witness"] = evidence;
        let mut altered = observed.clone();
        altered["settlement"]["balances"]["payerNativeAfter"] = "45".into();
        assert!(journal.base_record(&binding, &altered, true, 2).is_err());
        journal.base_record(&binding, &observed, true, 2).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        let mut moved = observed.clone();
        moved["blockHash"] = format!("0x{}", "dd".repeat(32)).into();
        for stale in [single, lagging, moved, missing] {
            assert_eq!(
                journal
                    .base_record(&binding, &stale, true, 3)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CONFLICT"
            );
        }
        assert_eq!(
            journal
                .base_record(&binding, &observed, true, 3)
                .unwrap()
                .revision,
            3
        );
    }

    fn base_state_observation() -> (Value, Value, Value) {
        let (binding, mut mined) = base_split_observation();
        let payer = binding["transaction"]["from"].as_str().unwrap();
        let hash = |byte: &str| format!("0x{}", byte.repeat(32));
        mined["status"] = "SUCCESS".into();
        mined["blockNumber"] = "0x5".into();
        mined["blockHash"] = hash("cc").into();
        mined["transactionIndex"] = "0x1".into();
        // The payer also earns the beneficiary credit.
        let mut native = json!({(payer):"44"});
        for suffix in [0x19, 0x1a, 0x1b] {
            native[format!("0x42{suffix:038x}")] = "3".into();
        }
        let mut accounts = json!({});
        for (owner, after) in native.as_object().unwrap() {
            accounts[owner] = json!({"before":"2","after":after});
        }
        mined["settlement"] = json!({"status":"SUCCESS","balances":{
            "payerNativeAfter":"44","beneficiary":payer,"nonceBefore":9,"nonceAfter":10,
            "nativeAccounts":accounts}});
        let mut proved = mined.clone();
        proved["stateProof"] = json!({"blockHash":mined["blockHash"],"stateRoot":hash("dd"),
            "executor":binding["executor"]["target"],"executorCodeHash":hash("ee"),
            "payer":payer,"nonceAfter":10,"nativeAccounts":native});
        (binding, mined, proved)
    }

    #[test]
    fn base_state_proof_upgrade_binds_accounts_and_survives_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base-state");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (binding, mined, mut proved) = base_state_observation();
        let payer = binding["transaction"]["from"].as_str().unwrap();
        let hash = |byte: &str| format!("0x{}", byte.repeat(32));
        journal.base_record(&binding, &mined, true, 0).unwrap();
        for (field, value) in [
            ("blockHash", json!(hash("aa"))),
            ("stateRoot", json!("0x01")),
            ("executor", json!(payer)),
            ("executorCodeHash", json!(null)),
            ("payer", binding["transaction"]["to"].clone()),
            ("nonceAfter", json!(9)),
            ("nativeAccounts", json!({(payer):"44"})),
            ("unknown", json!(true)),
        ] {
            let mut invalid = proved.clone();
            invalid["stateProof"][field] = value;
            assert_eq!(
                journal
                    .base_record(&binding, &invalid, true, 1)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CORRUPT"
            );
        }
        let mut invalid = proved.clone();
        invalid["stateProof"]["nativeAccounts"][format!("0x42{:038x}", 0x19)] = "4".into();
        assert!(journal.base_record(&binding, &invalid, true, 1).is_err());
        journal.base_record(&binding, &proved, true, 1).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        let mut replaced = proved.clone();
        replaced["stateProof"]["stateRoot"] = hash("ff").into();
        for stale in [mined, replaced] {
            assert_eq!(
                journal
                    .base_record(&binding, &stale, true, 2)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CONFLICT"
            );
        }
        proved["witness"] = json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":true});
        proved["finality"] = json!({"blockNumber":"0x5","blockHash":hash("cc"),
            "finalizedTagCoversReceipt":true});
        proved["settlement"]["balances"]["poolAudit"] = json!({});
        journal
            .base_record_with_pool_checks(&binding, &proved, true, true, 2)
            .unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        assert_eq!(
            journal
                .base_record_with_pool_checks(&binding, &proved, true, true, 3)
                .unwrap()
                .revision,
            3
        );
    }

    #[test]
    fn base_token_proof_upgrade_preserves_the_proved_ledger() {
        for (binding, _) in [base_split_observation(), slipstream_observation()] {
            check_base_token_proof(binding);
        }
    }

    fn check_base_token_proof(binding: Value) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base-token");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (_, _, mut previous) = base_state_observation();
        previous["bindingHash"] = binding["binding_hash"].clone();
        let sell = binding["allowance"]["token"].as_str().unwrap();
        let buy = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
        let owner = binding["allowance"]["owner"].as_str().unwrap();
        let spender = binding["allowance"]["spender"].as_str().unwrap();
        let recipient = format!("0x{:040x}", 102);
        let settlement = &mut previous["settlement"];
        settlement["sellToken"] = sell.into();
        settlement["buyToken"] = buy.into();
        settlement["recipient"] = recipient.clone().into();
        let balances = &mut settlement["balances"];
        balances["callerSellAfter"] = "0".into();
        balances["recipientBuyAfter"] = "130".into();
        journal.base_record(&binding, &previous, true, 0).unwrap();
        let mut proved = previous.clone();
        let mut pools = json!({});
        let mut sold = json!({(owner):"0",(spender):"1"});
        let mut bought = json!({(recipient):"130",(spender):"2"});
        for pool in binding["pool_state_hashes"].as_object().unwrap().keys() {
            pools[pool] = json!({"sell":{"after":"300"},"buy":{"after":"400"}});
            sold[pool] = "300".into();
            bought[pool] = "400".into();
        }
        proved["settlement"]["balances"]["poolAudit"] = json!({
            "pools":pools,"executor":{"sell":{"after":"1"},"buy":{"after":"2"}},
            "allowance":{"after":"0"}});
        proved["tokenProof"] = json!({"blockHash":previous["blockHash"],
        "stateRoot":previous["stateProof"]["stateRoot"],
        "allowance":{"token":sell,"owner":owner,"spender":spender,"after":"0"},
        "tokens":{
            (sell):{"balances":sold,"codeHash":"0x8a3a1f6a9f9dce633117adee5b458245835a8645a8c8726a26382a4622508b1c"},
            (buy):{"balances":bought,"codeHash":"0xa6705a10bb756b5dea144591118be77d7af0c3eee3bf2dfe2583dcb0364fefab",
                "implementation":{"address":"0x2ce6311ddae708829bc0784c967b7d77d19fd779",
                    "codeHash":"0x11b75a237997ab8328f65b2d5a55c10f0346d0a175741ed42ddf4f2c66b9e873"}}
        }});
        for pointer in [
            "/stateProof".to_owned(),
            "/tokenProof/stateRoot".to_owned(),
            "/tokenProof/allowance/after".to_owned(),
            format!("/tokenProof/tokens/{buy}/implementation/address"),
            format!("/tokenProof/tokens/{sell}/balances/{owner}"),
        ] {
            let mut invalid = proved.clone();
            *invalid.pointer_mut(&pointer).unwrap() = json!("7");
            assert_eq!(
                journal
                    .base_record_with_pool_checks(&binding, &invalid, true, true, 1)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CORRUPT"
            );
        }
        journal
            .base_record_with_pool_checks(&binding, &proved, true, true, 1)
            .unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        let mut downgraded = proved.clone();
        downgraded.as_object_mut().unwrap().remove("tokenProof");
        let mut replaced = proved.clone();
        replaced["tokenProof"]["allowance"]["after"] = "8".into();
        replaced["settlement"]["balances"]["poolAudit"]["allowance"]["after"] = "8".into();
        for bad in [downgraded, replaced] {
            assert_eq!(
                journal
                    .base_record_with_pool_checks(&binding, &bad, true, true, 2)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CONFLICT"
            );
        }
        assert_eq!(
            journal
                .base_record_with_pool_checks(&binding, &proved, true, true, 2)
                .unwrap()
                .revision,
            2
        );
    }

    #[test]
    fn base_finality_upgrade_pins_the_common_header_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("finality");
        let mut journal = Journal::open(&path, 1).unwrap();
        let (binding, mut mined) = base_observation("finality");
        let hash = |byte: &str| format!("0x{}", byte.repeat(32));
        mined["status"] = "SUCCESS".into();
        mined["blockNumber"] = "0x5".into();
        mined["blockHash"] = hash("cc").into();
        mined["transactionIndex"] = "0x1".into();
        mined["settlement"] = json!({"status":"SUCCESS","balances":{"payerNativeAfter":"44"}});
        mined["witness"] = json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":true});
        journal.base_record(&binding, &mined, true, 0).unwrap();
        let mut strict = mined.clone();
        strict["finality"] = json!({"blockNumber":"0x5","blockHash":hash("cc"),
            "finalizedTagCoversReceipt":true});
        for number in ["0x4", "0x05", "0xA", "0x46", "0x10000000000000000"] {
            let mut invalid = strict.clone();
            invalid["finality"]["blockNumber"] = number.into();
            invalid["finality"]["blockHash"] = hash("dd").into();
            assert!(journal.base_record(&binding, &invalid, true, 1).is_err());
        }
        for (key, value) in [
            ("blockHash", json!(hash("dd"))),
            ("extra", json!(true)),
            ("finalizedTagCoversReceipt", json!(false)),
        ] {
            let mut invalid = strict.clone();
            invalid["finality"][key] = value;
            assert!(journal.base_record(&binding, &invalid, true, 1).is_err());
        }
        let mut lagging = strict.clone();
        lagging["witness"]["finalizedTagCoversReceipt"] = false.into();
        assert!(journal.base_record(&binding, &lagging, true, 1).is_err());
        journal.base_record(&binding, &strict, true, 1).unwrap();
        let mut next = strict.clone();
        next["finality"]["blockNumber"] = "0x45".into();
        next["finality"]["blockHash"] = hash("dd").into();
        let mut altered = next.clone();
        altered["settlement"]["balances"]["payerNativeAfter"] = "45".into();
        assert!(journal.base_record(&binding, &altered, true, 2).is_err());
        journal.base_record(&binding, &next, true, 2).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 1).unwrap();
        let mut fork = next.clone();
        fork["finality"]["blockHash"] = hash("ee").into();
        let mut moved = next.clone();
        moved["blockHash"] = hash("ee").into();
        for invalid in [mined, strict, fork, moved] {
            assert_eq!(
                journal
                    .base_record(&binding, &invalid, true, 3)
                    .unwrap_err()
                    .0,
                "RECEIPT_JOURNAL_CONFLICT"
            );
        }
        let unchanged = journal.base_record(&binding, &next, true, 3).unwrap();
        assert_eq!((unchanged.revision, unchanged.reorganizations), (3, 0));
    }

    #[test]
    fn base_journal_rejects_corruption_and_rehashed_replay() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base");
        let (binding, missing) = base_observation("original");
        let mut j = Journal::open(&path, 2).unwrap();
        let mut invalid = missing.clone();
        invalid["finalized"] = true.into();
        assert!(j.base_record(&binding, &invalid, false, 0).is_err());
        let mut swapped = binding.clone();
        swapped["plan_hash"] = "other".into();
        assert!(j.base_record(&swapped, &missing, false, 0).is_err());
        let first = j.base_record(&binding, &missing, false, 0).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("signedTransaction"));
        // Valid outer sequence, hash and predecessor, stale inner revision.
        j.append(&first).unwrap();
        drop(j);
        assert!(Journal::open(&path, 2).is_err());
        std::fs::write(&path, raw.replace("NOT_OBSERVED", "REVERTED")).unwrap();
        assert!(Journal::open(&path, 2).is_err());
    }
}

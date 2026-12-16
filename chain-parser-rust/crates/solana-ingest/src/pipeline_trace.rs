//! One bounded observation per baseline attempt or assembled Bank, never per account.
use super::Parser;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::hash::{BuildHasher, RandomState};
use std::time::Instant;
use xone_domain::BlockRef;

#[derive(Clone, Copy)]
enum Failure<'a> {
    Shutdown,
    Error(&'a str),
}

impl<'a> Failure<'a> {
    fn classify(stage: &str, code: &'a str, stopping: bool) -> Self {
        // A shutdown can race a real source or commit error. Only the
        // baseline cancellation path returns this lifecycle error on stop.
        match (stage, code, stopping) {
            ("baseline", "PARSER_ALREADY_STARTED_OR_CLOSED", true) => Self::Shutdown,
            _ => Self::Error(code),
        }
    }
}

// A guard also records a failed step when the stream exits via `?`. Only
// sampled attempts build a JSON object, and unstarted steps stay absent.
#[derive(Default)]
pub(super) struct Step(Option<u64>);

impl Step {
    pub(super) fn start(&mut self) -> Timer<'_> {
        Timer { elapsed_us: &mut self.0, started: Instant::now() }
    }
}

pub(super) struct Timer<'a> {
    elapsed_us: &'a mut Option<u64>,
    started: Instant,
}

impl Drop for Timer<'_> {
    fn drop(&mut self) {
        *self.elapsed_us = Some(self.started.elapsed().as_micros().min(u64::MAX as u128) as u64);
    }
}

pub(super) struct Attempt {
    pipeline: &'static str,
    started: Instant,
    pub(super) slot: Option<u64>,
    hash: Option<String>,
    reorg: bool,
    reported: bool,
    pub(super) commit_snapshot: Step,
    pub(super) committed_wal: Step,
    pub(super) checkpoint_committed: Step,
    pub(super) finalize_publication: Step,
}

impl Attempt {
    pub(super) fn new(pipeline: &'static str) -> Self {
        Self {
            pipeline,
            started: Instant::now(),
            slot: None,
            hash: None,
            reorg: false,
            reported: false,
            commit_snapshot: Step::default(),
            committed_wal: Step::default(),
            checkpoint_committed: Step::default(),
            finalize_publication: Step::default(),
        }
    }

    pub(super) fn bank(&mut self, slot: u64, hash: &str) {
        self.slot = Some(slot);
        self.hash =
            (hash.len() <= 44 && crate::bank_manifest::key(hash).is_ok()).then(|| hash.to_owned());
    }

    pub(super) fn baseline(&mut self, block: &BlockRef, previous: Option<&BlockRef>) {
        self.bank(block.number_or_slot, &block.hash);
        self.reorg = previous.is_some_and(|old| {
            block.number_or_slot < old.number_or_slot
                || (block.number_or_slot == old.number_or_slot && block.hash != old.hash)
                || (old.number_or_slot.checked_add(1) == Some(block.number_or_slot)
                    && block.parent_hash != old.hash)
        });
    }

    pub(super) fn complete(&mut self, parser: &Parser, chain: &str, published: bool) {
        self.emit(parser, chain, published, None);
        *self = Self::new(self.pipeline);
    }

    pub(super) fn failure(&mut self, parser: &Parser, chain: &str, code: &str) {
        if self.reported
            || matches!(
                code,
                "STREAM_WAL_SEGMENT_ROTATED"
                    | "STREAM_FRAME_ONLY_SEGMENT_ROTATED"
                    | "STREAM_SCOPE_PREWARMED"
            )
        {
            return;
        }
        self.reported = true;
        let failure = Failure::classify(self.pipeline, code, *parser.stream_stop.borrow());
        self.emit(parser, chain, false, Some(failure));
    }

    fn emit(&self, parser: &Parser, chain: &str, published: bool, failure: Option<Failure<'_>>) {
        let every = parser
            .config
            .config
            .logging
            .trace_sample_every
            .unwrap_or(100);
        let Some(mut fields) = self.fields(chain, published, failure, every) else {
            return;
        };
        // Only correlate a matching visible image. Never block the owner on diagnostics.
        if published {
            if let Some(store) = parser.stores.get(chain).and_then(|s| s.try_lock().ok()) {
                if let Some(snapshot) = store.current_ref() {
                    let r = &snapshot.reference;
                    if Some(r.block.number_or_slot) == self.slot
                        && Some(&r.block.hash) == self.hash.as_ref()
                    {
                        fields["online_generation"] = json!(r.online_generation);
                        fields["canonical_epoch"] = json!(r.canonical_epoch);
                        fields["journal_seq"] = json!(r.journal_seq);
                        fields["writer_epoch"] = json!(r.writer_epoch);
                    }
                }
            }
        }
        let level = if matches!(failure, Some(Failure::Error(_))) {
            "error"
        } else if self.reorg {
            "warn"
        } else {
            "info"
        };
        parser.logger.event(level, "block_pipeline_trace", fields);
    }

    fn fields(
        &self,
        chain: &str,
        published: bool,
        failure: Option<Failure<'_>>,
        every: u32,
    ) -> Option<Value> {
        let error = match failure {
            Some(Failure::Error(code)) => Some(code),
            _ => None,
        };
        let fork = error.is_some_and(|code| {
            matches!(
                code,
                "STREAM_FORK_OR_SKIP"
                    | "STREAM_FINALIZED_FORK"
                    | "STREAM_DEAD_FORK_DESCENDANT"
                    | "STREAM_FINALIZED_PARENT_CONFLICT"
                    | "STREAM_FINALIZED_BANK_REGRESSION"
                    | "STREAM_FINALIZED_BANK_STATE_CONFLICT"
                    | "STREAM_FINALIZED_WITNESS_CONFLICT"
                    | "FINALIZED_BASELINE_CONFLICT"
                    | "FINALIZED_BASELINE_REGRESSION"
                    | "FINALIZED_BASELINE_PARENT_CONFLICT"
            )
        });
        let reorg = self.reorg || fork;
        let mut digest = Sha256::new();
        digest.update(chain.as_bytes());
        digest.update(b"\n");
        if let Some(hash) = &self.hash {
            digest.update(hash.as_bytes());
        } else {
            // A failed source may not even have supplied a slot.
            digest.update(RandomState::new().hash_one(self.started).to_be_bytes());
        }
        let id = digest.finalize();
        let mut prefix = [0; 8];
        prefix.copy_from_slice(&id[..8]);
        if !reorg && failure.is_none() && u64::from_be_bytes(prefix) % u64::from(every.max(1)) != 0
        {
            return None;
        }
        let outcome = if matches!(failure, Some(Failure::Shutdown)) {
            "cancelled"
        } else if error.is_some() {
            "error"
        } else if reorg {
            "reorg"
        } else if published {
            "success"
        } else {
            "intermediate"
        };
        let mut fields = json!({
            "chain_key": chain,
            "stage": self.pipeline,
            "outcome": outcome,
            "reorg": reorg,
            "trace_id": hex::encode(&id[..16]),
            "span_id": format!("{:016x}", RandomState::new().hash_one(self.started)),
            "duration_us": self.started.elapsed().as_micros().min(u64::MAX as u128) as u64,
        });
        for (name, step) in [
            ("commit_snapshot", &self.commit_snapshot),
            ("committed_wal", &self.committed_wal),
            ("checkpoint_committed", &self.checkpoint_committed),
            ("finalize_publication", &self.finalize_publication),
        ] {
            if let Some(us) = step.0 {
                fields["publication_us"][name] = json!(us);
            }
        }
        if let Some(slot) = self.slot {
            fields["block_number"] = json!(slot);
        }
        if let Some(hash) = &self.hash {
            fields["block_hash"] = json!(hash);
        }
        // Never serialize arbitrary error text or provider input.
        if let Some(code) = error {
            fields["error_code"] = json!(if fork { code } else { "PIPELINE_FAILED" });
        } else if matches!(failure, Some(Failure::Shutdown)) {
            fields["reason"] = json!("shutdown");
        }
        Some(fields)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_steps_are_bounded_by_attempt_and_include_failed_step() {
        let mut trace = Attempt::new("yellowstone");
        assert!(trace.fields("solana", false, None, 1).unwrap().get("publication_us").is_none());
        drop(trace.commit_snapshot.start());
        drop(trace.committed_wal.start());
        let fail_checkpoint = |trace: &mut Attempt| -> Result<(), ()> {
            let _timer = trace.checkpoint_committed.start();
            Err(())?;
            Ok(())
        };
        assert!(fail_checkpoint(&mut trace).is_err());
        let failed = trace.fields("solana", false, Some(Failure::Error("failed")), 1).unwrap();
        assert_eq!(failed["error_code"], "PIPELINE_FAILED");
        assert_eq!(failed["publication_us"].as_object().unwrap().len(), 3);
        assert!(failed["publication_us"].get("finalize_publication").is_none());
        drop(trace.finalize_publication.start());
        let complete = trace.fields("solana", true, None, 1).unwrap();
        let steps = &complete["publication_us"];
        let sum: u64 = ["commit_snapshot", "committed_wal", "checkpoint_committed", "finalize_publication"]
            .iter().map(|name| steps[*name].as_u64().unwrap()).sum();
        assert!(sum <= complete["duration_us"].as_u64().unwrap());
    }

    #[test]
    fn only_stopped_baseline_lifecycle_errors_are_cancellations() {
        let closed = "PARSER_ALREADY_STARTED_OR_CLOSED";
        let observe = |stage, code, stopping| {
            let failure = Failure::classify(stage, code, stopping);
            Attempt::new(stage)
                .fields("solana", false, Some(failure), 1_000_000)
                .unwrap()
        };
        let cancelled = observe("baseline", closed, true);
        assert_eq!(cancelled["outcome"], "cancelled");
        assert_eq!(cancelled["reason"], "shutdown");
        assert!(cancelled.get("error_code").is_none());
        for fields in [
            observe("baseline", closed, false),
            observe("yellowstone", closed, true),
            observe("baseline", "BASELINE_DEADLINE", true),
            observe("baseline", "BASELINE_DEADLINE", false),
        ] {
            assert_eq!(fields["outcome"], "error");
            assert_eq!(fields["error_code"], "PIPELINE_FAILED");
            assert!(fields.get("reason").is_none());
        }
        let fork = observe("baseline", "FINALIZED_BASELINE_CONFLICT", true);
        assert_eq!(fork["outcome"], "error");
        assert_eq!(fork["error_code"], "FINALIZED_BASELINE_CONFLICT");
        assert_eq!(fork["reorg"], true);
    }

    #[test]
    fn samples_by_block_and_preserves_all_forks_and_failures() {
        let mut trace = Attempt::new("yellowstone");
        let mut sampled = 0;
        for slot in 0u64..1000 {
            let hash = bs58::encode(Sha256::digest(slot.to_be_bytes())).into_string();
            trace.bank(slot, &hash);
            assert!(trace.fields("solana", true, None, 1).is_some());
            if let Some(fields) = trace.fields("solana", true, None, 100) {
                sampled += 1;
                assert_eq!(fields["outcome"], "success");
                let other = trace.fields("solana", false, None, 100).unwrap();
                assert_eq!(other["outcome"], "intermediate");
                assert_eq!(fields["trace_id"], other["trace_id"]);
            }
            let error = trace
                .fields(
                    "solana",
                    false,
                    Some(Failure::Error("STREAM_FINALIZED_FORK")),
                    1_000_000,
                )
                .unwrap();
            assert_eq!(error["reorg"], true);
            assert_eq!(error["block_number"], slot);
            assert_eq!(error["block_hash"], hash);
            assert_eq!(error["outcome"], "error");
        }
        assert!((1..40).contains(&sampled));
    }

    #[test]
    fn same_slot_replacement_is_traced_without_raw_input() {
        let mut trace = Attempt::new("baseline");
        let block = BlockRef {
            chain_key: "solana".into(),
            number_or_slot: 10,
            hash: "https://private.endpoint/".into(),
            parent_hash: String::new(),
            timestamp_ms: 0,
        };
        let old = BlockRef {
            hash: "old".into(),
            ..block.clone()
        };
        trace.baseline(&block, Some(&old));
        assert_eq!(
            trace.fields("solana", true, None, 1_000_000).unwrap()["outcome"],
            "reorg"
        );
        let error = Attempt::new("baseline")
            .fields(
                "solana",
                false,
                Some(Failure::Error(&block.hash)),
                1_000_000,
            )
            .unwrap();
        assert!(error.get("block_number").is_none());
        assert!(error.get("block_hash").is_none());
        assert!(!error.to_string().contains("private"));
    }
}

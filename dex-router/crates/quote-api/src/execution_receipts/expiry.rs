use super::*;

impl Receipt {
    pub(super) fn expiry_review(&self) -> Option<&Value> {
        self.error.as_ref()?.get("expiryReview")
    }

    // Historical dual-source observations predate expiry reviews. Restore
    // them for refresh, but keep their reservation until corroborated.
    pub(super) fn missing_expiry_review(&self) -> bool {
        self.state == State::Expired
            && self.expiry_review().is_none()
            && (self.preparation["rpcSourceSelection"]["configuredSources"]
                .as_u64()
                .is_some_and(|n| n > 1)
                || self.fee_preflight.as_ref().is_some_and(|fee| {
                    !fee["finalizedBlockReview"]["witnessFingerprint"].is_null()
                }))
    }

    pub(super) fn occupies_pending(&self) -> bool {
        self.state.refreshable() && (self.state != State::Expired || self.missing_expiry_review())
    }

    pub(crate) fn expiry_review_for(
        &self,
        primary: &str,
        witness: &str,
        primary_height: u64,
        witness_height: u64,
        primary_context_slot: u64,
        witness_context_slot: u64,
    ) -> Result<Value> {
        let invalid = || err("RECEIPT_WITNESS_INVALID");
        self.validate_sources(primary, witness)?;
        let last = self.preparation["lastValidBlockHeight"]
            .as_u64()
            .ok_or_else(invalid)?;
        let floor =
            crate::transaction_lifecycle::receipt_minimum_slot(self).map_err(|_| invalid())?;
        if self.state != State::Expired
            || self.slot.is_some()
            || self.confirmation_status.is_some()
            || self.witness.is_some()
            || self.settlement.is_some()
            || self.failure_fee.is_some()
            || primary_height.min(witness_height) <= last
            || primary_context_slot.min(witness_context_slot) < floor
        {
            return Err(invalid());
        }
        Ok(json!({
            "code":"SIGNATURE_NOT_OBSERVED",
            "height":primary_height,
            "expiryReview":{
                "primaryFingerprint":primary,
                "witnessFingerprint":witness,
                "lastValidBlockHeight":last,
                "primaryHeight":primary_height,
                "witnessHeight":witness_height,
                "primaryContextSlot":primary_context_slot,
                "witnessContextSlot":witness_context_slot
            }
        }))
    }

    pub(super) fn validate_expiry(&self) -> Result<()> {
        let Some(review) = self.expiry_review() else {
            return Ok(());
        };
        let invalid = || err("RECEIPT_WITNESS_INVALID");
        let expected = self.expiry_review_for(
            review["primaryFingerprint"].as_str().ok_or_else(invalid)?,
            review["witnessFingerprint"].as_str().ok_or_else(invalid)?,
            review["primaryHeight"].as_u64().ok_or_else(invalid)?,
            review["witnessHeight"].as_u64().ok_or_else(invalid)?,
            review["primaryContextSlot"].as_u64().ok_or_else(invalid)?,
            review["witnessContextSlot"].as_u64().ok_or_else(invalid)?,
        )?;
        if self.error.as_ref() != Some(&expected) {
            return Err(invalid());
        }
        Ok(())
    }

    pub(super) fn same_expiry_sources(&self, next: &Self) -> bool {
        let (Some(old), Some(new)) = (self.expiry_review(), next.expiry_review()) else {
            return false;
        };
        old["primaryFingerprint"] == new["primaryFingerprint"]
            && old["witnessFingerprint"] == new["witnessFingerprint"]
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::receipt;
    use super::*;

    fn paired() -> Receipt {
        let mut intent = receipt();
        intent.preparation = json!({
            "observedSlot":5, "lastValidBlockHeight":40,
            "rpcSourceSelection":{"policy":"ONE_ENDPOINT_PER_ATTEMPT",
                "configuredSources":2,"selectedSourceFingerprint":"a".repeat(64)}
        });
        intent.fee_preflight = Some(json!({"minimumSendContextSlot":8}));
        intent
    }

    fn expired(intent: &Receipt) -> Receipt {
        Receipt {
            state: State::Expired,
            error: Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":41})),
            ..intent.clone()
        }
    }

    #[test]
    fn legacy_expiry_reserves_capacity_until_review_and_allows_late_fill() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let intent = paired();
        let legacy = expired(&intent);
        let mut journal = Journal::open(&path, 1).unwrap();
        journal.reserve(intent).unwrap();
        assert!(journal.update(legacy.clone()).is_err());
        journal.append(&legacy).unwrap();
        drop(journal);

        let mut another = receipt();
        another.signature = bs58::encode([9u8; 64]).into_string();
        let mut journal = Journal::open(&path, 1).unwrap();
        assert!(journal.reserve(another.clone()).is_err());
        let primary = "a".repeat(64);
        let witness = "b".repeat(64);
        let mut reviewed = legacy.clone();
        reviewed.error = Some(
            reviewed
                .expiry_review_for(&primary, &witness, 41, 42, 8, 9)
                .unwrap(),
        );
        journal
            .update_solana_if_current(&legacy, reviewed.clone())
            .unwrap();
        drop(journal);

        let mut journal = Journal::open(&path, 1).unwrap();
        assert_eq!(journal.get(&reviewed.signature), Some(reviewed.clone()));
        assert!(journal.update(legacy).is_err());
        let mut later = reviewed.clone();
        later.updated_at_ms += 1;
        later.error = Some(
            later
                .expiry_review_for(&primary, &witness, 42, 43, 9, 10)
                .unwrap(),
        );
        let sequence = journal.sequence;
        assert_eq!(
            journal.update_solana_if_current(&reviewed, later).unwrap(),
            reviewed
        );
        assert_eq!(journal.sequence, sequence);
        journal.reserve(another).unwrap();
        let mut fill = Receipt {
            state: State::Finalized,
            slot: Some(71),
            confirmation_status: Some("finalized".into()),
            settlement: Some(
                json!({"verified":true,"transactionSha256":reviewed.transaction_sha256}),
            ),
            error: None,
            ..reviewed.clone()
        };
        fill.witness = Some(fill.witness_for(&primary, &witness).unwrap());
        journal
            .update_solana_if_current(&reviewed, fill.clone())
            .unwrap();
        drop(journal);
        assert_eq!(
            Journal::open(&path, 1).unwrap().get(&fill.signature),
            Some(fill)
        );
    }

    #[test]
    fn expiry_regression_preserves_first_review_and_replay_rejects_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let mut journal = Journal::open(&path, 1).unwrap();
        let intent = paired();
        let mut first = expired(&intent);
        let primary = "a".repeat(64);
        let witness = "b".repeat(64);
        first.error = Some(
            first
                .expiry_review_for(&primary, &witness, 44, 45, 12, 13)
                .unwrap(),
        );
        journal.reserve(intent).unwrap();
        journal.update(first.clone()).unwrap();
        let sequence = journal.sequence;
        let mut later = first.clone();
        later.updated_at_ms += 1;
        for (a, b, x, y) in [
            (43, 46, 13, 14),
            (45, 44, 13, 14),
            (45, 46, 11, 14),
            (45, 46, 13, 12),
            (41, 41, 8, 8),
        ] {
            later.error = Some(
                later
                    .expiry_review_for(&primary, &witness, a, b, x, y)
                    .unwrap(),
            );
            assert_eq!(
                journal
                    .update_solana_if_current(&first, later.clone())
                    .unwrap(),
                first
            );
            assert_eq!(journal.sequence, sequence);
        }
        let mut invalid = later.clone();
        invalid.error.as_mut().unwrap()["expiryReview"]["primaryContextSlot"] = json!(7);
        assert!(journal.update_solana_if_current(&first, invalid).is_err());
        let unknown = Receipt {
            state: State::Unknown,
            error: None,
            ..later.clone()
        };
        assert!(journal.update_solana_if_current(&first, unknown).is_err());
        assert!(journal.update(later.clone()).is_err());
        journal.append(&later).unwrap();
        drop(journal);
        assert!(Journal::open(&path, 1).is_err());
    }

    #[test]
    fn expiry_binds_both_sources_heights_slots_and_empty_outcome() {
        let primary = "a".repeat(64);
        let witness = "b".repeat(64);
        let mut row = expired(&paired());
        row.fee_preflight.as_mut().unwrap()["finalizedBlockReview"] =
            json!({"primaryFingerprint":primary,"witnessFingerprint":witness});
        row.error = Some(
            row.expiry_review_for(&primary, &witness, 41, 42, 8, 9)
                .unwrap(),
        );
        row.validate_expiry().unwrap();
        for (key, value) in [
            ("primaryFingerprint", json!("c".repeat(64))),
            ("witnessFingerprint", json!("c".repeat(64))),
            ("primaryHeight", json!(40)),
            ("witnessHeight", json!(40)),
            ("lastValidBlockHeight", json!(39)),
            ("primaryContextSlot", json!(7)),
            ("witnessContextSlot", json!(7)),
        ] {
            let mut invalid = row.clone();
            invalid.error.as_mut().unwrap()["expiryReview"][key] = value;
            assert!(invalid.validate_expiry().is_err(), "{key}");
        }
        let mut invalid = row.clone();
        invalid.state = State::Unknown;
        assert!(invalid.validate_expiry().is_err());
        row.failure_fee = Some(json!({}));
        assert!(row.validate_expiry().is_err());
    }

    #[test]
    fn replay_rejects_rehashed_inconsistent_expiry_height() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("receipts");
        let intent = paired();
        let mut row = expired(&intent);
        row.error = Some(
            row.expiry_review_for(&"a".repeat(64), &"b".repeat(64), 41, 42, 8, 9)
                .unwrap(),
        );
        row.error.as_mut().unwrap()["height"] = json!(43);
        let mut journal = Journal::open(&path, 1).unwrap();
        journal.reserve(intent).unwrap();
        journal.append(&row).unwrap();
        drop(journal);
        assert!(Journal::open(&path, 1).is_err());
    }
}

use serde::{Deserialize, Serialize};
use xone_domain::{err, Gap, HistoryGapArchiveRef, Result, SnapshotRef, SCHEMA_VERSION};

use super::{i, Lease, Postgres};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournalRecoveryFloor {
    pub reference: SnapshotRef,
    pub kind: String,
    pub source: String,
    pub history_gaps: Vec<Gap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_gap_archive: Option<HistoryGapArchiveRef>,
    pub topic_id: String,
    pub next_offset: i64,
}

impl JournalRecoveryFloor {
    pub(super) fn validate(&self, lease: &Lease) -> Result<()> {
        if self.reference.owner_service != lease.owner_service
            || self.reference.owner_assignment_version != lease.assignment
        {
            return Err(err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"));
        }
        self.validate_position(lease)
    }

    fn validate_position(&self, lease: &Lease) -> Result<()> {
        let r = &self.reference;
        if r.block.chain_key != lease.chain
            || r.owner_service.is_empty()
            || !(1..=lease.assignment).contains(&r.owner_assignment_version)
            || r.schema_version != SCHEMA_VERSION
            || r.journal_seq == 0
            || !(1..=lease.writer_epoch).contains(&r.writer_epoch)
            || !(1..=lease.generation).contains(&r.online_generation)
            || !(1..=lease.canonical_epoch).contains(&r.canonical_epoch)
            || r.block.hash.is_empty()
            || r.adapter_set_hash.is_empty()
            || r.scope_hash.is_empty()
            || !matches!(
                self.kind.as_str(),
                "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "ONLINE_SCOPE_REVOKED"
            )
            || !valid_topic_id(&self.topic_id)
            || !(3..i64::MAX).contains(&self.next_offset)
            || self.history_gaps.iter().any(|gap| {
                gap.from > gap.to || gap.to >= r.block.number_or_slot || gap.reason.is_empty()
            })
        {
            return Err(err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"));
        }
        if let Some(archive) = &self.history_gap_archive {
            archive.validate(&lease.chain)?;
        }
        Ok(())
    }
}

pub(super) fn valid_topic_id(id: &str) -> bool {
    id.len() == 32
        && id.bytes().any(|b| b != b'0')
        && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn persisted_floor_writer_epoch_is_older(floor_epoch: u64, lease_epoch: u64) -> bool {
    floor_epoch < lease_epoch
}

pub(super) fn encode_projection<'a>(
    floor: Option<(&'a str, &'a JournalRecoveryFloor)>,
) -> Result<(Option<String>, Option<&'a str>, Option<&'a str>)> {
    match floor {
        Some((topic, floor)) => Ok((
            Some(
                serde_json::to_string(floor)
                    .map_err(|_| err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"))?,
            ),
            Some(topic),
            Some(floor.topic_id.as_str()),
        )),
        None => Ok((None, None, None)),
    }
}

impl Postgres {
    /// Read only the current committed projection on the writable primary,
    /// under the exact live lease and previously bound native topic UUID.
    pub async fn journal_recovery_floor(
        &self,
        lease: &Lease,
        topic: &str,
        topic_id: &str,
    ) -> Result<Option<JournalRecoveryFloor>> {
        if !valid_topic_id(topic_id) || lease.journal_seq == 0 {
            return Err(err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"));
        }
        let client = self.client().await?;
        let result = client
            .query_opt(
                "SELECT l.journal_recovery_floor::text
             FROM xone.chain_lease l JOIN xone.chain_registry r USING (chain_key)
               JOIN xone.chain_journal_binding b USING (chain_key)
             WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3
               AND r.owner_service=$4 AND r.assignment_version=$5
               AND l.journal_seq=$6 AND l.expires_at>clock_timestamp()
               AND b.topic_name=$7 AND b.topic_id=$8::text::uuid
               AND NOT pg_is_in_recovery() AND current_setting('transaction_read_only')='off'",
                &[
                    &lease.chain,
                    &lease.holder,
                    &i(lease.writer_epoch)?,
                    &lease.owner_service,
                    &i(lease.assignment)?,
                    &i(lease.journal_seq)?,
                    &topic,
                    &topic_id,
                ],
            )
            .await;
        let row = self
            .write_result(&client, result, "CONTROL_JOURNAL_RECOVERY_FLOOR")
            .await?
            .ok_or_else(|| err("CONTROL_JOURNAL_RECOVERY_FLOOR_UNAVAILABLE"))?;
        let raw: Option<String> = row
            .try_get(0)
            .map_err(|_| err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"))?;
        let Some(raw) = raw else { return Ok(None) };
        let floor: JournalRecoveryFloor = serde_json::from_str(&raw)
            .map_err(|_| err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"))?;
        floor.validate_position(lease)?;
        if floor.topic_id != topic_id || floor.reference.journal_seq != lease.journal_seq {
            return Err(err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"));
        }
        if !persisted_floor_writer_epoch_is_older(
            floor.reference.writer_epoch,
            lease.writer_epoch,
        ) {
            return Err(err("CONTROL_JOURNAL_RECOVERY_FLOOR_INVALID"));
        }
        self.check_journal_assignment(lease, &floor.reference)
            .await?;
        Ok(Some(floor))
    }
}

#[cfg(test)]
mod tests {
    use super::persisted_floor_writer_epoch_is_older;

    #[test]
    fn persisted_block_floor_requires_an_older_writer_epoch() {
        assert!(persisted_floor_writer_epoch_is_older(3, 4));
        assert!(!persisted_floor_writer_epoch_is_older(4, 4));
        assert!(!persisted_floor_writer_epoch_is_older(5, 4));
    }
}

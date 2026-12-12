//! A checkpoint notice is advisory. It is carried on BEGIN so that the existing
//! writer transaction and marker cover it without moving the Unit's offsets.
use super::{digest, RemotePublication};
use crate::Frame;
use rdkafka::message::Headers;
use serde::{Deserialize, Serialize};
use xone_domain::{err, Result, SnapshotRef};

pub const HEADER: &str = "CHECKPOINT_AVAILABLE";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notice {
    reference: SnapshotRef,
    next_offset: i64,
    manifest_sha256: String,
    payload_sha256: String,
}

impl Notice {
    pub fn from_publication(p: &RemotePublication) -> Result<Self> {
        Ok(Self {
            reference: p.manifest.reference.clone(),
            next_offset: p
                .manifest
                .cursor
                .next_offset
                .parse()
                .map_err(|_| err("CHECKPOINT_CURSOR"))?,
            manifest_sha256: p.manifest_sha256.clone(),
            payload_sha256: p.manifest.sha256.clone(),
        })
    }

    fn eligible(&self, next: &SnapshotRef) -> bool {
        let old = &self.reference;
        old.block.chain_key == next.block.chain_key
            && old.block.number_or_slot <= next.block.number_or_slot
            && old.journal_seq > 0
            && old.journal_seq < next.journal_seq
            && old.owner_service == next.owner_service
            && old.owner_assignment_version == next.owner_assignment_version
            && old.writer_epoch == next.writer_epoch
            && old.canonical_epoch == next.canonical_epoch
            && old.online_generation == next.online_generation
            && old.schema_version == next.schema_version
            && old.scope_hash == next.scope_hash
            && old.adapter_set_hash == next.adapter_set_hash
            && self.next_offset > 0
            && digest(&self.manifest_sha256)
            && digest(&self.payload_sha256)
    }

    pub(crate) fn encode(&self, next: &SnapshotRef) -> Result<Option<Vec<u8>>> {
        if !self.eligible(next) {
            return Ok(None);
        }
        let raw = serde_json::to_vec(self).map_err(|_| err("CHECKPOINT_DECLARATION_INVALID"))?;
        if raw.len() > 4096 {
            return Err(err("CHECKPOINT_DECLARATION_INVALID"));
        }
        Ok(Some(raw))
    }
}

pub(crate) fn validate(headers: Option<&impl Headers>, offset: i64, frame: &Frame) -> Result<()> {
    let Some(headers) = headers else {
        return Ok(());
    };
    let invalid = || err("CHECKPOINT_DECLARATION_INVALID");
    let mut seen = false;
    for header in headers.iter().filter(|h| h.key == HEADER) {
        let raw = header
            .value
            .filter(|raw| raw.len() <= 4096)
            .ok_or_else(invalid)?;
        let notice: Notice = serde_json::from_slice(raw).map_err(|_| invalid())?;
        if seen
            || frame.kind != "BEGIN"
            || notice.next_offset > offset
            || notice.encode(&frame.reference)?.as_deref() != Some(raw)
        {
            return Err(invalid());
        }
        seen = true;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdkafka::message::{Header, OwnedHeaders};

    #[test]
    fn canonical_notice_is_bound_to_the_next_writer_and_prior_offset() {
        let snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json"))
                .unwrap();
        let notice = Notice {
            reference: snapshot.reference.clone(),
            next_offset: 9,
            manifest_sha256: "a".repeat(64),
            payload_sha256: "b".repeat(64),
        };
        let unit = crate::Unit {
            snapshot,
            kind: "ONLINE_BASELINE_COMMIT".into(),
            normalized_facts: None,
        };
        let mut frame = crate::encode(&unit, 1024).unwrap().remove(0);
        frame.reference.journal_seq += 1;
        let raw = notice.encode(&frame.reference).unwrap().unwrap();
        let headers = OwnedHeaders::new().insert(Header {
            key: HEADER,
            value: Some(raw.as_slice()),
        });
        validate(Some(&headers), 10, &frame).unwrap();
        assert!(validate(Some(&headers), 8, &frame).is_err());
        frame.reference.writer_epoch += 1;
        assert!(validate(Some(&headers), 10, &frame).is_err());
        assert!(notice.encode(&frame.reference).unwrap().is_none());
    }
}

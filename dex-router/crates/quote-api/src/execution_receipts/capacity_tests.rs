use super::tests::receipt;
use super::*;

const SEND: u64 = 64 << 10;
const TERMINAL: u64 = 96 << 10;

fn submitted(intent: &Receipt) -> Receipt {
    Receipt {
        state: State::Submitted,
        updated_at_ms: 2,
        ..intent.clone()
    }
}

fn finalized(prior: &Receipt) -> Receipt {
    Receipt {
        state: State::Finalized,
        updated_at_ms: prior.updated_at_ms + 1,
        slot: Some(71),
        confirmation_status: Some("finalized".into()),
        settlement: Some(json!({"verified":true,"transactionSha256":prior.transaction_sha256})),
        error: None,
        ..prior.clone()
    }
}

#[test]
fn reserve_accounts_for_newline_send_and_settlement_before_writing_intent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipts");
    let intent = receipt();
    // Measure a real entry, including its hash envelope and newline.
    let mut probe = Journal::open(&dir.path().join("probe"), 2).unwrap();
    probe.reserve(intent.clone()).unwrap();
    let intent_size = probe.file.metadata().unwrap().len();
    let mut journal = Journal::open(&path, 2).unwrap();
    journal.bytes = MAX_JOURNAL_BYTES - (intent_size + SEND + TERMINAL) + 1;
    assert_eq!(
        journal.reserve(intent.clone()).unwrap_err().0,
        "RECEIPT_JOURNAL_LIMIT"
    );
    assert_eq!(journal.sequence, 0);
    assert_eq!(journal.file.metadata().unwrap().len(), 0);
    assert!(journal.get(&intent.signature).is_none());

    journal.bytes -= 1;
    assert!(journal.reserve(intent.clone()).unwrap().1);
    assert_eq!(journal.bytes, MAX_JOURNAL_BYTES - SEND - TERMINAL);
    assert_eq!(
        journal.reserve(intent.clone()).unwrap(),
        (intent.clone(), false)
    );
    assert_eq!(journal.file.metadata().unwrap().len(), intent_size);
    let sent = submitted(&intent);
    journal
        .update_solana_if_current(&intent, sent.clone())
        .unwrap();
    let fill = finalized(&sent);
    journal
        .update_solana_if_current(&sent, fill.clone())
        .unwrap();
    drop(journal);
    let restored = Journal::open(&path, 2).unwrap();
    assert_eq!(restored.sequence, 3);
    assert_eq!(restored.get(&fill.signature), Some(fill));
}

#[test]
fn restart_preserves_all_reservations_across_shared_writers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipts");
    let first = receipt();
    let second = Receipt {
        signature: bs58::encode([9u8; 64]).into_string(),
        ..receipt()
    };
    let mut journal = Journal::open(&path, 3).unwrap();
    journal.reserve(first.clone()).unwrap();
    journal.update(submitted(&first)).unwrap();
    journal.reserve(second.clone()).unwrap();
    drop(journal);

    let mut journal = Journal::open(&path, 3).unwrap();
    journal.bytes = MAX_JOURNAL_BYTES - (2 * TERMINAL + SEND);
    let before = std::fs::read(&path).unwrap();
    // The generic append path is shared by the EVM journals.
    assert_eq!(
        journal.append(&json!({"revision":1})).unwrap_err().0,
        "RECEIPT_JOURNAL_LIMIT"
    );
    let processing = Receipt {
        state: State::Processed,
        confirmation_status: Some("processed".into()),
        slot: Some(70),
        ..submitted(&first)
    };
    assert_eq!(
        journal.update(processing).unwrap_err().0,
        "RECEIPT_JOURNAL_LIMIT"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(journal.get(&first.signature), Some(submitted(&first)));
    journal.update(finalized(&submitted(&first))).unwrap();
    journal.update(submitted(&second)).unwrap();
    journal.update(finalized(&submitted(&second))).unwrap();
    assert_eq!(journal.sequence, 6);
}

#[test]
fn legacy_overcommit_allows_progress_without_exceeding_the_hard_limit() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&dir.path().join("receipts"), 2).unwrap();
    let intent = receipt();
    journal.reserve(intent.clone()).unwrap();
    let sent = submitted(&intent);
    journal.bytes = MAX_JOURNAL_BYTES - 8192;
    journal.update(sent.clone()).unwrap();
    let after_send = journal.bytes;
    let fill = finalized(&sent);
    journal.bytes = MAX_JOURNAL_BYTES - 1;
    assert_eq!(
        journal.update(fill.clone()).unwrap_err().0,
        "RECEIPT_JOURNAL_LIMIT"
    );
    assert_eq!(journal.get(&intent.signature), Some(sent));
    journal.bytes = after_send;
    journal.update(fill).unwrap();
    assert_eq!(journal.sequence, 3);
    assert!(journal.bytes <= MAX_JOURNAL_BYTES);
}

#[test]
fn unknown_height_fluctuations_do_not_spend_journal_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let mut journal = Journal::open(&dir.path().join("receipts"), 1).unwrap();
    let mut intent = receipt();
    intent.preparation["lastValidBlockHeight"] = json!(40);
    journal.reserve(intent.clone()).unwrap();
    let unknown = Receipt {
        state: State::Unknown,
        error: Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":38})),
        ..submitted(&intent)
    };
    journal.update(unknown.clone()).unwrap();
    let bytes = journal.bytes;
    for height in [39, 37, 40] {
        let next = Receipt {
            updated_at_ms: 3,
            error: Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":height})),
            ..unknown.clone()
        };
        assert_eq!(
            journal.update_solana_if_current(&unknown, next).unwrap(),
            unknown
        );
    }
    assert_eq!(journal.bytes, bytes);
    let expired = Receipt {
        state: State::Expired,
        updated_at_ms: 4,
        error: Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":41})),
        ..unknown.clone()
    };
    journal.update_solana_if_current(&unknown, expired).unwrap();
    assert_eq!(journal.sequence, 3);
}

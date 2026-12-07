//! Wire fixtures follow the pinned upstream geyser.proto tag numbers, independently
//! of the parser implementation; no generated transaction re-encoding is involved.
use solana_instruction_error::InstructionError;
use solana_transaction_error::TransactionError;
use xone_solana_ingest::stream::*;
fn varint(mut n: u64) -> Vec<u8> {
    let mut out = vec![];
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
    out
}
fn scalar(tag: u64, n: u64) -> Vec<u8> {
    [varint(tag << 3), varint(n)].concat()
}
fn bytes(tag: u64, data: &[u8]) -> Vec<u8> {
    [
        varint(tag << 3 | 2),
        varint(data.len() as u64),
        data.to_vec(),
    ]
    .concat()
}
fn hash(slot: u8) -> String {
    bs58::encode([slot; 32]).into_string()
}
fn limits() -> StreamLimits {
    StreamLimits {
        max_bytes: 100_000,
        max_slots: 4,
        max_updates: 100,
    }
}
fn record(raw: Vec<u8>) -> CapturedFrame {
    CapturedFrame {
        cursor: WalCursor::start(),
        wal_generation: 1,
        frame: RawFrame {
            source: SourceSession {
                source_id: "p".into(),
                session_id: "s".into(),
            },
            sequence: 1,
            receive_timestamp_ms: 9,
            protobuf: raw,
        },
    }
}
fn info() -> Vec<u8> {
    [
        bytes(1, &[1; 32]),
        scalar(2, 100),
        bytes(3, &[2; 32]),
        scalar(4, 1),
        scalar(5, u64::MAX),
        bytes(6, b"data"),
        scalar(7, 99),
        bytes(8, &[4; 64]),
    ]
    .concat()
}
fn tx_info() -> Vec<u8> {
    [
        bytes(1, &[4; 64]),
        scalar(2, 1),
        bytes(3, &signed_transaction(4)),
        bytes(4, &tx_meta()),
        scalar(5, 0),
    ]
    .concat()
}
fn signed_transaction(signature_byte: u8) -> Vec<u8> {
    let message = [bytes(1, &scalar(1, 1)), bytes(2, &[1; 32]), bytes(3, &[11; 32])].concat();
    [bytes(1, &[signature_byte; 64]), bytes(2, &message)].concat()
}

fn tx_meta() -> Vec<u8> {
    [bytes(1, &bytes(1, &[0, 0, 0, 0])), scalar(2, 5000), scalar(16, 42)].concat()
}

fn project_receipt(transaction: &[u8], meta: &[u8]) -> xone_domain::Result<YellowstoneEvent> {
    let info = [
        bytes(1, &[4; 64]),
        bytes(3, transaction),
        bytes(4, meta),
    ].concat();
    project_yellowstone(
        &record(bytes(4, &[bytes(1, &info), scalar(2, 11), scalar(3, 123)].concat())),
        limits(),
    )
}

#[test]
fn native_receipt_checks_balances_logs_and_return_data_before_assembly() {
    let base = [scalar(2, 5), scalar(3, 100), bytes(4, &varint(95))].concat();
    let token = |index, amount: &[u8]| {
        bytes(7, &[
            scalar(1, index),
            bytes(2, hash(2).as_bytes()),
            bytes(3, &[scalar(2, 6), bytes(3, amount)].concat()),
        ].concat())
    };
    let log = bytes(6, b"Program log: valid");
    let returned = bytes(14, &[bytes(1, &[1; 32]), bytes(2, b"result")].concat());
    let valid = [base.clone(), token(0, b"18446744073709551615"), log.clone(), returned.clone()].concat();
    let transaction = signed_transaction(4);
    assert!(matches!(project_receipt(&transaction, &valid).unwrap(), YellowstoneEvent::Transaction(_)));

    for (meta, reason) in [
        (scalar(3, 100), "STREAM_TRANSACTION_LAMPORT_BALANCES"),
        ([base.clone(), scalar(4, 0)].concat(), "STREAM_TRANSACTION_LAMPORT_BALANCES"),
        ([base.clone(), token(1, b"0")].concat(), "STREAM_TRANSACTION_TOKEN_BALANCES"),
        ([base.clone(), token(0, b"0"), token(0, b"1")].concat(), "STREAM_TRANSACTION_TOKEN_BALANCES"),
        ([base.clone(), token(0, b"01")].concat(), "STREAM_TRANSACTION_TOKEN_BALANCES"),
        ([base.clone(), token(0, b"18446744073709551616")].concat(), "STREAM_TRANSACTION_TOKEN_BALANCES"),
        ([base.clone(), bytes(6, &[0xff])].concat(), "STREAM_TRANSACTION_LOG_MESSAGES"),
        ([base.clone(), log, scalar(11, 1)].concat(), "STREAM_TRANSACTION_LOG_MESSAGES"),
        ([base.clone(), bytes(14, &bytes(1, &[1; 31]))].concat(), "STREAM_TRANSACTION_RETURN_DATA"),
        ([base, returned, scalar(15, 1)].concat(), "STREAM_TRANSACTION_RETURN_DATA"),
    ] {
        assert_eq!(project_receipt(&transaction, &meta).unwrap_err().0, reason);
    }
    assert!(project_receipt(&transaction, &tx_meta()).is_ok(), "preserve fee-only receipts with no recorded balances");

    let address_lookup = [bytes(1, &[12; 32]), bytes(2, &[0])].concat();
    let message = [bytes(1, &scalar(1, 1)), bytes(2, &[9; 32]), bytes(3, &[11; 32]),
        scalar(5, 1), bytes(6, &address_lookup)].concat();
    let versioned = [bytes(1, &[4; 64]), bytes(2, &message)].concat();
    let loaded = bytes(12, &[13; 32]);
    let balances = [bytes(3, &[100, 0]), bytes(4, &[95, 0]), loaded.clone(), token(1, b"1")].concat();
    assert!(project_receipt(&versioned, &balances).is_ok());
    let missing_loaded_balance = [bytes(3, &[100]), bytes(4, &[95]), loaded].concat();
    assert_eq!(project_receipt(&versioned, &missing_loaded_balance).unwrap_err().0,
        "STREAM_TRANSACTION_LAMPORT_BALANCES");
}

fn project_instruction_receipt(
    failure: &[u8],
    groups: &[(u64, &[Option<u64>])],
    omitted: bool,
    lookup: bool,
) -> xone_domain::Result<YellowstoneEvent> {
    let mut message = [
        bytes(1, &scalar(1, 1)),
        bytes(2, &[9; 32]),
        bytes(2, &[10; 32]),
        bytes(3, &[11; 32]),
        bytes(4, &scalar(1, 1)),
        bytes(4, &scalar(1, 1)),
    ]
    .concat();
    if lookup {
        message.extend(scalar(5, 1));
        message.extend(bytes(6, &[bytes(1, &[12; 32]), bytes(2, &[0])].concat()));
    }
    let transaction = [bytes(1, &[4; 64]), bytes(2, &message)].concat();
    let mut meta = [
        bytes(1, &bytes(1, failure)),
        scalar(2, 5000),
        bytes(3, &[1, 0]),
        bytes(4, &[1, 0]),
    ].concat();
    for (index, heights) in groups {
        let mut group = scalar(1, *index);
        for height in *heights {
            let mut instruction = scalar(1, 1);
            if let Some(height) = height {
                instruction.extend(scalar(4, *height));
            }
            group.extend(bytes(2, &instruction));
        }
        meta.extend(bytes(5, &group));
    }
    if omitted {
        meta.extend(scalar(10, 1));
    }
    let info = [bytes(1, &[4; 64]), bytes(3, &transaction), bytes(4, &meta)].concat();
    let raw = bytes(4, &[bytes(1, &info), scalar(2, 11), scalar(3, 123)].concat());
    project_yellowstone(&record(raw), limits())
}

#[test]
fn failed_transaction_allows_recorded_cpi_through_the_failing_instruction() {
    let failure = |index| {
        wincode::serialize(&TransactionError::InstructionError(index, InstructionError::Custom(7)))
            .unwrap()
    };
    let error = failure(0);
    let YellowstoneEvent::Transaction(tx) =
        project_instruction_receipt(&error, &[(0, &[None, Some(3), Some(2)])], false, false)
            .unwrap()
    else {
        panic!()
    };
    assert!(tx.failed);
    assert_eq!(tx.instruction_count, 2);
    assert_eq!(tx.inner_instruction_count, 3);

    for (groups, omitted, reason) in [
        (&[(1, &[Some(2)][..])][..], false, "STREAM_TRANSACTION_INNER_GROUP"),
        (
            &[(0, &[Some(3)][..])][..],
            false,
            "STREAM_TRANSACTION_INNER_STACK_HEIGHT",
        ),
        (
            &[(0, &[Some(2), Some(4)][..])][..],
            false,
            "STREAM_TRANSACTION_INNER_STACK_HEIGHT",
        ),
        (&[(0, &[Some(2)][..])][..], true, "STREAM_TRANSACTION_INNER_GROUP"),
    ] {
        assert_eq!(
            project_instruction_receipt(&error, groups, omitted, false).unwrap_err().0,
            reason
        );
    }
    assert_eq!(
        project_instruction_receipt(&failure(2), &[], true, false).unwrap_err().0,
        "STREAM_TRANSACTION_FAILURE_INDEX"
    );
    assert_eq!(
        project_instruction_receipt(&error, &[], true, true).unwrap_err().0,
        "STREAM_TRANSACTION_ACCOUNT_LAYOUT"
    );
    let loading_failure = wincode::serialize(&TransactionError::AddressLookupTableNotFound).unwrap();
    assert!(project_instruction_receipt(&loading_failure, &[], true, true).is_ok());
}

#[test]
fn transaction_error_checks_payload_and_legacy_borsh_message() {
    let mut error =
        wincode::serialize(&TransactionError::InstructionError(0, InstructionError::BorshIoError))
            .unwrap();
    assert!(project_instruction_receipt(&error, &[], true, false).is_ok());
    error.extend(3u64.to_le_bytes());
    error.extend(b"old");
    assert!(project_instruction_receipt(&error, &[], true, false).is_ok());
    error.pop();
    for invalid in [&[][..], &[0, 0, 0, 0, 1], &error] {
        assert_eq!(
            project_instruction_receipt(invalid, &[], true, false).unwrap_err().0,
            "STREAM_TRANSACTION_ERROR_PAYLOAD"
        );
    }
}

fn full_block() -> Vec<u8> {
    full_block_with(&info(), &tx_info())
}

fn full_block_with(account: &[u8], transaction: &[u8]) -> Vec<u8> {
    [
        scalar(1, 11),
        bytes(2, hash(11).as_bytes()),
        scalar(7, 10),
        bytes(8, hash(10).as_bytes()),
        scalar(9, 1),
        bytes(6, transaction),
        scalar(10, 1),
        bytes(11, account),
        scalar(12, 0),
        scalar(14, 123),
    ]
    .concat()
}
#[test]
fn pinned_account_and_transaction_fields_preserve_native_identity_and_nested_bytes() {
    let raw = bytes(
        2,
        &[bytes(1, &info()), scalar(2, 11), scalar(4, 123)].concat(),
    );
    let YellowstoneEvent::Account(a) = project_yellowstone(&record(raw), limits()).unwrap() else {
        panic!()
    };
    assert_eq!(
        a.bank,
        BankId {
            slot: 11,
            bank_id: 123
        }
    );
    assert_eq!(a.pubkey, [1; 32]);
    assert_eq!(a.owner, [2; 32]);
    assert_eq!(a.write_version, 99);
    assert_eq!(a.rent_epoch, u64::MAX);
    assert_eq!(a.txn_signature, Some([4; 64]));
    assert!(a.executable);
    let raw = bytes(
        4,
        &[bytes(1, &tx_info()), scalar(2, 11), scalar(3, 123)].concat(),
    );
    let YellowstoneEvent::Transaction(tx) = project_yellowstone(&record(raw), limits()).unwrap()
    else {
        panic!()
    };
    assert!(tx.is_vote);
    assert_eq!(tx.transaction, signed_transaction(4));
    assert_eq!(tx.meta, tx_meta());
    assert!(tx.failed);
    assert_eq!(tx.fee_lamports, 5000);
    assert_eq!(tx.compute_units_consumed, Some(42));
}

#[test]
fn rejects_a_primary_signature_outside_the_signed_transaction() {
    let info = [
        bytes(1, &[4; 64]),
        bytes(3, &signed_transaction(5)),
        bytes(4, &tx_meta()),
    ].concat();
    let raw = bytes(4, &[bytes(1, &info), scalar(2, 11), scalar(3, 123)].concat());
    let error = project_yellowstone(&record(raw), limits()).unwrap_err();
    assert_eq!(error.0, "STREAM_TRANSACTION_SIGNATURE_MISMATCH");
}
#[test]
fn native_full_block_and_metadata_counts_project_without_making_a_scope_seal() {
    let YellowstoneEvent::ProviderBlock(block) =
        project_yellowstone(&record(bytes(5, &full_block())), limits()).unwrap()
    else {
        panic!()
    };
    assert_eq!(block.metadata.bank.bank_id, 123);
    assert_eq!(block.updated_account_count, 1);
    assert_eq!(block.accounts.len(), 1);
    assert_eq!(block.transactions.len(), 1);
    assert_eq!(block.metadata.parent.blockhash, hash(10));
    let raw = bytes(
        7,
        &[
            scalar(1, 11),
            bytes(2, hash(11).as_bytes()),
            scalar(6, 10),
            bytes(7, hash(10).as_bytes()),
            scalar(8, 1),
            scalar(9, 0),
            scalar(10, 123),
        ]
        .concat(),
    );
    assert!(matches!(
        project_yellowstone(&record(raw), limits()).unwrap(),
        YellowstoneEvent::Metadata(_)
    ));
}
#[test]
fn missing_native_bank_identity_unknown_status_and_partial_tx_are_rejected() {
    for raw in [
        bytes(2, &[bytes(1, &info()), scalar(2, 11)].concat()),
        bytes(
            3,
            &[scalar(1, 11), scalar(2, 10), scalar(3, 99), scalar(5, 123)].concat(),
        ),
        bytes(
            4,
            &[
                bytes(1, &[bytes(1, &[4; 64]), bytes(3, b"tx")].concat()),
                scalar(2, 11),
                scalar(3, 123),
            ]
            .concat(),
        ),
        bytes(10, b"transaction-status-is-not-a-transaction"),
        vec![0xff],
    ] {
        assert!(project_yellowstone(&record(raw), limits()).is_err());
    }
}
#[test]
fn actual_bankless_slot_status_is_observation_and_never_an_account_barrier() {
    for status in [3, 4] {
        let event = project_yellowstone(
            &record(bytes(3, &[scalar(1, 11), scalar(3, status)].concat())),
            limits(),
        )
        .unwrap();
        assert!(matches!(
            event,
            YellowstoneEvent::BanklessSlot { slot: 11, .. }
        ));
    }
    let event = project_yellowstone(
        &record(bytes(
            3,
            &[scalar(1, 11), scalar(2, 10), scalar(3, 2), scalar(5, 123)].concat(),
        )),
        limits(),
    )
    .unwrap();
    assert!(matches!(
        event,
        YellowstoneEvent::Slot(SlotUpdate {
            status: SlotStatus::Finalized,
            ..
        })
    ));
}
#[test]
fn malformed_duplicate_oneof_and_oversized_projection_fail_before_admission() {
    let valid = bytes(5, &full_block());
    assert!(project_yellowstone(
        &record(valid.clone()),
        StreamLimits {
            max_updates: 1,
            ..limits()
        }
    )
    .is_err());
    assert!(project_yellowstone(
        &record(valid.clone()),
        StreamLimits {
            max_bytes: 16,
            ..limits()
        }
    )
    .is_err());
    assert!(
        project_yellowstone(&record([valid.clone(), bytes(6, b"")].concat()), limits()).is_err()
    );
    let truncated = valid[..valid.len() - 1].to_vec();
    assert!(project_yellowstone(&record(truncated), limits()).is_err());
}

#[test]
fn finalized_bank_checks_transaction_bound_writes_against_the_receipts() {
    let program = xone_domain::spl_token_2022::PROGRAM;
    let program_key = bs58::decode(program).into_vec().unwrap();
    let mint = hash(6);
    let authority = hash(7);
    let token = [
        scalar(1, 1),
        bytes(2, mint.as_bytes()),
        bytes(3, &[scalar(2, 6), bytes(3, b"7")].concat()),
        bytes(4, authority.as_bytes()),
        bytes(5, program.as_bytes()),
    ]
    .concat();
    for (signature, writable, lamports, amount, expected) in [
        (4, true, 100, 7u64, None),
        (
            3,
            true,
            100,
            7,
            Some("STREAM_ACCOUNT_WRITE_TRANSACTION_MISSING"),
        ),
        (4, false, 100, 7, Some("STREAM_ACCOUNT_WRITE_NOT_WRITABLE")),
        (
            4,
            true,
            101,
            7,
            Some("STREAM_ACCOUNT_WRITE_LAMPORT_MISMATCH"),
        ),
        (4, true, 100, 8, Some("STREAM_ACCOUNT_WRITE_TOKEN_MISMATCH")),
    ] {
        let (lookup_field, loaded_field) = if writable { (2, 12) } else { (3, 13) };
        let lookup = [bytes(1, &[12; 32]), bytes(lookup_field, &[0])].concat();
        let message = [
            bytes(1, &scalar(1, 1)),
            bytes(2, &[9; 32]),
            bytes(3, &[11; 32]),
            scalar(5, 1),
            bytes(6, &lookup),
        ]
        .concat();
        let signed = [bytes(1, &[4; 64]), bytes(2, &message)].concat();
        let meta = [
            scalar(2, 5),
            scalar(3, 110),
            scalar(3, 90),
            scalar(4, 95),
            scalar(4, 100),
            bytes(8, &token),
            bytes(loaded_field, &[1; 32]),
        ]
        .concat();
        let tx = [bytes(1, &[4; 64]), bytes(3, &signed), bytes(4, &meta)].concat();
        let mut data = vec![0u8; 165];
        data[..32].fill(6);
        data[32..64].fill(7);
        data[64..72].copy_from_slice(&amount.to_le_bytes());
        data[108] = 1;
        let write = [
            bytes(1, &[1; 32]),
            scalar(2, lamports),
            bytes(3, &program_key),
            bytes(6, &data),
            scalar(7, 99),
            bytes(8, &[signature; 64]),
        ]
        .concat();
        let captured = record(bytes(5, &full_block_with(&write, &tx)));
        let YellowstoneEvent::ProviderBlock(block) =
            project_yellowstone(&captured, limits()).unwrap()
        else {
            panic!("expected provider block");
        };
        let source = captured.frame.source.clone();
        let manifest = AccountCompletion::VersionedBankManifest {
            bank: block.metadata.bank.clone(),
            parent: block.metadata.parent.clone(),
            blockhash: block.metadata.blockhash.clone(),
            expected_account_updates: 1,
            final_versions: std::collections::BTreeMap::from([(
                [1; 32],
                ExpectedAccountVersion::of(&block.accounts[0]),
            )]),
        };
        let mut assembler = StreamAssembler::new(limits()).unwrap();
        assembler
            .anchor(
                BankAnchor {
                    bank: BankId {
                        slot: 10,
                        bank_id: 10,
                    },
                    blockhash: hash(10),
                },
                source.clone(),
                1,
                std::collections::BTreeSet::from([[1; 32]]),
                captured.wal_generation,
            )
            .unwrap();
        project_and_admit(&mut assembler, &captured, limits()).unwrap();
        assembler.seal_accounts(&source, manifest).unwrap();
        assert!(assembler.commit_next().unwrap().is_none());
        let mut finalized = record(bytes(
            3,
            &[scalar(1, 11), scalar(2, 10), scalar(3, 2), scalar(5, 123)].concat(),
        ));
        finalized.frame.sequence = 2;
        project_and_admit(&mut assembler, &finalized, limits()).unwrap();
        match expected {
            None => assert!(assembler.commit_next().unwrap().is_some()),
            Some(reason) => {
                assert_eq!(assembler.commit_next().unwrap_err().0, reason);
                assert!(assembler.needs_reanchor());
            }
        }
    }
}

#[test]
fn captured_real_frames_replay_with_independent_manifest_but_never_restore_live_readiness() {
    struct Temp(std::path::PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "xone-real-stream-replay-{}-{unique}",
        std::process::id()
    ));
    let dir = Temp(path);
    let wal_limits = FrameWalLimits {
        max_frame_bytes: 10_000,
        max_total_bytes: 100_000,
        max_records: 8,
    };
    let mut wal = FrameWal::open(&dir.0, "solana:test", wal_limits).unwrap();
    let source = record(vec![]).frame.source;
    let anchor = BankAnchor {
        bank: BankId {
            slot: 10,
            bank_id: 10,
        },
        blockhash: hash(10),
    };
    let scope = std::collections::BTreeSet::from([[1; 32]]);
    let mut live = StreamAssembler::new(limits()).unwrap();
    live.anchor(
        anchor.clone(),
        source.clone(),
        1,
        scope.clone(),
        wal.generation(),
    )
    .unwrap();
    let mut first = record(bytes(5, &full_block())).frame;
    first.sequence = 1;
    capture_decode_admit(&mut wal, &mut live, first, |r| {
        project_yellowstone(r, limits())
    })
    .unwrap();
    let mut second = record(bytes(
        3,
        &[scalar(1, 11), scalar(2, 10), scalar(3, 2), scalar(5, 123)].concat(),
    ))
    .frame;
    second.sequence = 2;
    let cursor = capture_decode_admit(&mut wal, &mut live, second, |r| {
        project_yellowstone(r, limits())
    })
    .unwrap();
    let expected = AccountUpdate {
        bank: BankId {
            slot: 11,
            bank_id: 123,
        },
        pubkey: [1; 32],
        owner: [2; 32],
        lamports: 100,
        executable: true,
        rent_epoch: u64::MAX,
        write_version: 99,
        is_startup: false,
        txn_signature: Some([4; 64]),
        data: b"data".to_vec(),
    };
    let manifest = AccountCompletion::VersionedBankManifest {
        bank: expected.bank.clone(),
        parent: ParentBank {
            slot: 10,
            blockhash: hash(10),
        },
        blockhash: hash(11),
        expected_account_updates: 1,
        final_versions: std::collections::BTreeMap::from([(
            [1; 32],
            ExpectedAccountVersion::of(&expected),
        )]),
    };
    live.seal_accounts(&source, manifest.clone()).unwrap();
    let committed = live.commit_next().unwrap().unwrap();
    assert!(live.ready());
    wal.checkpoint(&cursor).unwrap();
    drop(wal);
    let wal = FrameWal::open(&dir.0, "solana:test", wal_limits).unwrap();
    assert_eq!(wal.recovery_cursor(), cursor);
    let mut replay = StreamAssembler::new(limits()).unwrap();
    replay
        .anchor(anchor, source.clone(), 1, scope, wal.generation())
        .unwrap();
    // The independent manifest is explicitly restored from its separate authority.
    // Raw Yellowstone protobuf cannot recreate it.
    replay.seal_accounts(&source, manifest).unwrap();
    replay_decode_admit(&wal, &mut replay, &WalCursor::start(), |r| {
        project_yellowstone(r, limits())
    })
    .unwrap();
    let restored = replay.commit_next().unwrap().unwrap();
    assert_eq!(restored.accounts, committed.accounts);
    assert!(!replay.ready());
    assert!(project_and_admit(&mut replay, &wal.read(1).unwrap(), limits()).is_err());
    assert!(replay.needs_reanchor());
}

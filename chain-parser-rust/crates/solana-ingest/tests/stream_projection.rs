//! Wire fixtures follow the pinned upstream geyser.proto tag numbers, independently
//! of the parser implementation; no generated transaction re-encoding is involved.
use ring::signature::{Ed25519KeyPair, KeyPair};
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
    let (_, signature) = legacy_transaction();
    [
        bytes(1, &payer()),
        scalar(2, 100),
        bytes(3, &[2; 32]),
        scalar(4, 1),
        scalar(5, u64::MAX),
        bytes(6, b"data"),
        scalar(7, 99),
        bytes(8, &signature),
    ]
    .concat()
}
fn tx_info() -> Vec<u8> {
    let (transaction, signature) = legacy_transaction();
    [
        bytes(1, &signature),
        scalar(2, 1),
        bytes(3, &transaction),
        bytes(4, &tx_meta()),
        scalar(5, 0),
    ]
    .concat()
}
fn signer(seed: u8) -> Ed25519KeyPair {
    Ed25519KeyPair::from_seed_unchecked(&[seed; 32]).unwrap()
}

fn payer() -> [u8; 32] {
    signer(4).public_key().as_ref().try_into().unwrap()
}

fn pack_signed(message: &[u8], wire: &[u8]) -> (Vec<u8>, [u8; 64]) {
    let signature: [u8; 64] = signer(4).sign(wire).as_ref().try_into().unwrap();
    (
        [bytes(1, &signature), bytes(2, message)].concat(),
        signature,
    )
}

fn legacy_transaction() -> (Vec<u8>, [u8; 64]) {
    let message = [
        bytes(1, &scalar(1, 1)),
        bytes(2, &payer()),
        bytes(3, &[11; 32]),
    ]
    .concat();
    let wire = [&[1, 0, 0, 1][..], &payer(), &[11; 32], &[0]].concat();
    pack_signed(&message, &wire)
}

fn lookup_transaction(writable: bool, with_instructions: bool) -> (Vec<u8>, [u8; 64]) {
    let lookup = [
        bytes(1, &[12; 32]),
        bytes(if writable { 2 } else { 3 }, &[0]),
    ]
    .concat();
    let mut message = [bytes(1, &scalar(1, 1)), bytes(2, &payer())].concat();
    let mut wire = vec![0x80, 1, 0, 0, if with_instructions { 2 } else { 1 }];
    wire.extend(payer());
    if with_instructions {
        message.extend(bytes(2, &[10; 32]));
        wire.extend([10; 32]);
    }
    message.extend(bytes(3, &[11; 32]));
    wire.extend([11; 32]);
    if with_instructions {
        for _ in 0..2 {
            message.extend(bytes(4, &scalar(1, 1)));
        }
        wire.extend([2, 1, 0, 0, 1, 0, 0]);
    } else {
        wire.push(0);
    }
    message.extend(scalar(5, 1));
    message.extend(bytes(6, &lookup));
    wire.push(1);
    wire.extend([12; 32]);
    wire.extend(if writable { [1, 0, 0] } else { [0, 1, 0] });
    pack_signed(&message, &wire)
}

fn tx_meta() -> Vec<u8> {
    [
        bytes(1, &bytes(1, &[0, 0, 0, 0])),
        scalar(2, 5000),
        scalar(16, 42),
    ]
    .concat()
}

fn project_receipt(
    transaction: &[u8],
    signature: &[u8; 64],
    meta: &[u8],
) -> xone_domain::Result<YellowstoneEvent> {
    let info = [bytes(1, signature), bytes(3, transaction), bytes(4, meta)].concat();
    project_yellowstone(
        &record(bytes(
            4,
            &[bytes(1, &info), scalar(2, 11), scalar(3, 123)].concat(),
        )),
        limits(),
    )
}

#[test]
fn native_receipt_checks_balances_logs_and_return_data_before_assembly() {
    let base = [scalar(2, 5), scalar(3, 100), bytes(4, &varint(95))].concat();
    let token = |index, amount: &[u8]| {
        bytes(
            7,
            &[
                scalar(1, index),
                bytes(2, hash(2).as_bytes()),
                bytes(3, &[scalar(2, 6), bytes(3, amount)].concat()),
            ]
            .concat(),
        )
    };
    let log = bytes(6, b"Program log: valid");
    let returned = bytes(14, &[bytes(1, &[1; 32]), bytes(2, b"result")].concat());
    let valid = [
        base.clone(),
        token(0, b"18446744073709551615"),
        log.clone(),
        returned.clone(),
    ]
    .concat();
    let (transaction, signature) = legacy_transaction();
    assert!(matches!(
        project_receipt(&transaction, &signature, &valid).unwrap(),
        YellowstoneEvent::Transaction(_)
    ));

    for (meta, reason) in [
        (scalar(3, 100), "STREAM_TRANSACTION_LAMPORT_BALANCES"),
        (
            [base.clone(), scalar(4, 0)].concat(),
            "STREAM_TRANSACTION_LAMPORT_BALANCES",
        ),
        (
            [base.clone(), token(1, b"0")].concat(),
            "STREAM_TRANSACTION_TOKEN_BALANCES",
        ),
        (
            [base.clone(), token(0, b"0"), token(0, b"1")].concat(),
            "STREAM_TRANSACTION_TOKEN_BALANCES",
        ),
        (
            [base.clone(), token(0, b"01")].concat(),
            "STREAM_TRANSACTION_TOKEN_BALANCES",
        ),
        (
            [base.clone(), token(0, b"18446744073709551616")].concat(),
            "STREAM_TRANSACTION_TOKEN_BALANCES",
        ),
        (
            [base.clone(), bytes(6, &[0xff])].concat(),
            "STREAM_TRANSACTION_LOG_MESSAGES",
        ),
        (
            [base.clone(), log, scalar(11, 1)].concat(),
            "STREAM_TRANSACTION_LOG_MESSAGES",
        ),
        (
            [base.clone(), bytes(14, &bytes(1, &[1; 31]))].concat(),
            "STREAM_TRANSACTION_RETURN_DATA",
        ),
        (
            [base, returned, scalar(15, 1)].concat(),
            "STREAM_TRANSACTION_RETURN_DATA",
        ),
    ] {
        assert_eq!(
            project_receipt(&transaction, &signature, &meta)
                .unwrap_err()
                .0,
            reason
        );
    }
    assert!(
        project_receipt(&transaction, &signature, &tx_meta()).is_ok(),
        "preserve fee-only receipts with no recorded balances"
    );

    let (versioned, signature) = lookup_transaction(true, false);
    let loaded = bytes(12, &[13; 32]);
    let balances = [
        bytes(3, &[100, 0]),
        bytes(4, &[95, 0]),
        loaded.clone(),
        token(1, b"1"),
    ]
    .concat();
    assert!(project_receipt(&versioned, &signature, &balances).is_ok());
    let missing_loaded_balance = [bytes(3, &[100]), bytes(4, &[95]), loaded].concat();
    assert_eq!(
        project_receipt(&versioned, &signature, &missing_loaded_balance)
            .unwrap_err()
            .0,
        "STREAM_TRANSACTION_LAMPORT_BALANCES"
    );
}

fn project_instruction_receipt(
    failure: &[u8],
    groups: &[(u64, &[Option<u64>])],
    omitted: bool,
    lookup: bool,
) -> xone_domain::Result<YellowstoneEvent> {
    let (transaction, signature) = if lookup {
        lookup_transaction(true, true)
    } else {
        let message = [
            bytes(1, &scalar(1, 1)),
            bytes(2, &payer()),
            bytes(2, &[10; 32]),
            bytes(3, &[11; 32]),
            bytes(4, &scalar(1, 1)),
            bytes(4, &scalar(1, 1)),
        ]
        .concat();
        let wire = [
            &[1, 0, 0, 2][..],
            &payer(),
            &[10; 32],
            &[11; 32],
            &[2, 1, 0, 0, 1, 0, 0],
        ]
        .concat();
        pack_signed(&message, &wire)
    };
    let mut meta = [
        bytes(1, &bytes(1, failure)),
        scalar(2, 5000),
        bytes(3, &[1, 0]),
        bytes(4, &[1, 0]),
    ]
    .concat();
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
    project_receipt(&transaction, &signature, &meta)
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
    full_block_with_entries(account, transaction, &[])
}

fn full_block_with_entries(account: &[u8], transaction: &[u8], entries: &[Vec<u8>]) -> Vec<u8> {
    let mut block = [
        scalar(1, 11),
        bytes(2, hash(11).as_bytes()),
        scalar(7, 10),
        bytes(8, hash(10).as_bytes()),
        scalar(9, 1),
        bytes(6, transaction),
        scalar(10, 1),
        bytes(11, account),
        scalar(12, entries.len() as u64),
        scalar(14, 123),
    ]
    .concat();
    for entry in entries {
        block.extend(bytes(13, entry));
    }
    block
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
    assert_eq!(a.pubkey, payer());
    assert_eq!(a.owner, [2; 32]);
    assert_eq!(a.write_version, 99);
    assert_eq!(a.rent_epoch, u64::MAX);
    assert_eq!(a.txn_signature, Some(legacy_transaction().1));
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
    assert_eq!(tx.transaction, legacy_transaction().0);
    assert_eq!(tx.meta, tx_meta());
    assert!(tx.failed);
    assert_eq!(tx.fee_lamports, 5000);
    assert_eq!(tx.compute_units_consumed, Some(42));
}

#[test]
fn rejects_a_primary_signature_outside_the_signed_transaction() {
    let error = project_receipt(&legacy_transaction().0, &[4; 64], &tx_meta()).unwrap_err();
    assert_eq!(error.0, "STREAM_TRANSACTION_SIGNATURE_MISMATCH");
}

#[test]
fn rejects_a_replaced_legacy_blockhash_even_when_the_signature_fields_match() {
    let (mut transaction, signature) = legacy_transaction();
    *transaction.last_mut().unwrap() ^= 1;
    let error = project_receipt(&transaction, &signature, &tx_meta()).unwrap_err();
    assert_eq!(error.0, "STREAM_TRANSACTION_SIGNATURE_INVALID");
}

#[test]
fn v1_signatures_cover_the_inline_config_and_every_signer() {
    let cosigner = signer(5);
    let cosigner_key = cosigner.public_key().as_ref();
    let header = [scalar(1, 2), scalar(2, 1), scalar(3, 1)].concat();
    let instruction = [scalar(1, 2), bytes(2, &[0, 1]), bytes(3, b"abc")].concat();
    let message = [
        bytes(1, &header),
        bytes(2, &payer()),
        bytes(2, cosigner_key),
        bytes(2, &[10; 32]),
        bytes(3, &[11; 32]),
        bytes(4, &instruction),
        scalar(5, 1),
    ]
    .concat();
    let wire = [
        &[0x81, 2, 1, 1][..],
        &31u32.to_le_bytes(),
        &[11; 32],
        &[1, 3],
        &payer(),
        cosigner_key,
        &[10; 32],
        &7u64.to_le_bytes(),
        &100_000u32.to_le_bytes(),
        &2_000_000u32.to_le_bytes(),
        &32_768u32.to_le_bytes(),
        &[2, 2, 3, 0, 0, 1],
        b"abc",
    ]
    .concat();
    let primary: [u8; 64] = signer(4).sign(&wire).as_ref().try_into().unwrap();
    let secondary = cosigner.sign(&wire);
    let pack = |priority_fee, cosignature: &[u8]| {
        let config = [
            scalar(1, priority_fee),
            scalar(2, 100_000),
            scalar(3, 2_000_000),
            scalar(4, 32_768),
        ]
        .concat();
        let message = [message.clone(), bytes(7, &config)].concat();
        [
            bytes(1, &primary),
            bytes(1, cosignature),
            bytes(2, &message),
        ]
        .concat()
    };
    let meta = [scalar(2, 5), bytes(3, &[100, 0, 0]), bytes(4, &[95, 0, 0])].concat();
    assert!(project_receipt(&pack(7, secondary.as_ref()), &primary, &meta).is_ok());
    for changed in [pack(8, secondary.as_ref()), pack(7, &primary)] {
        let error = project_receipt(&changed, &primary, &meta).unwrap_err();
        assert_eq!(error.0, "STREAM_TRANSACTION_SIGNATURE_INVALID");
    }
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
fn native_entry_ranges_cover_the_block_in_entry_index_order() {
    let entry = |index, start, count, hash: &[u8]| {
        [
            scalar(1, 11),
            scalar(2, index),
            scalar(3, 0),
            bytes(4, hash),
            scalar(5, count),
            scalar(6, start),
            scalar(7, 123),
        ]
        .concat()
    };
    let data = entry(0, 0, 1, &[3; 32]);
    let tick = entry(1, 1, 0, &[4; 32]);
    let project = |entries: &[Vec<u8>]| {
        let block = full_block_with_entries(&info(), &tx_info(), entries);
        project_yellowstone(&record(bytes(5, &block)), limits())
    };
    let ordered = [tick.clone(), data.clone()];
    let YellowstoneEvent::ProviderBlock(block) = project(&ordered).unwrap() else {
        panic!("expected a full block");
    };
    assert_eq!(block.entries, ordered);

    for changed in [
        vec![entry(0, 1, 1, &[3; 32]), tick.clone()],
        vec![data.clone(), entry(1, 0, 0, &[4; 32])],
        vec![data.clone(), entry(1, 1, u64::MAX, &[4; 32])],
        vec![entry(0, 0, 0, &[3; 32])],
        vec![entry(0, 0, 1, &[3; 31])],
    ] {
        assert_eq!(project(&changed).unwrap_err().0, "STREAM_PROVIDER_ENTRY_LAYOUT");
    }
    assert_eq!(
        project(&[data.clone(), data]).unwrap_err().0,
        "STREAM_PROVIDER_BLOCK_CONFLICT"
    );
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
    for (linked, writable, lamports, amount, expected) in [
        (true, true, 100, 7u64, None),
        (
            false,
            true,
            100,
            7,
            Some("STREAM_ACCOUNT_WRITE_TRANSACTION_MISSING"),
        ),
        (
            true,
            false,
            100,
            7,
            Some("STREAM_ACCOUNT_WRITE_NOT_WRITABLE"),
        ),
        (
            true,
            true,
            101,
            7,
            Some("STREAM_ACCOUNT_WRITE_LAMPORT_MISMATCH"),
        ),
        (
            true,
            true,
            100,
            8,
            Some("STREAM_ACCOUNT_WRITE_TOKEN_MISMATCH"),
        ),
    ] {
        let loaded_field = if writable { 12 } else { 13 };
        let (signed, valid_signature) = lookup_transaction(writable, false);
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
        let tx = [
            bytes(1, &valid_signature),
            bytes(3, &signed),
            bytes(4, &meta),
        ]
        .concat();
        let write_signature = if linked { valid_signature } else { [3; 64] };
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
            bytes(8, &write_signature),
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
            native_transactions: None,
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
    let scope = std::collections::BTreeSet::from([payer()]);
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
        pubkey: payer(),
        owner: [2; 32],
        lamports: 100,
        executable: true,
        rent_epoch: u64::MAX,
        write_version: 99,
        is_startup: false,
        txn_signature: Some(legacy_transaction().1),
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
        native_transactions: None,
        final_versions: std::collections::BTreeMap::from([(
            payer(),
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

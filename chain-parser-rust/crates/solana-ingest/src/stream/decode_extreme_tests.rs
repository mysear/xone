use super::{transaction_message, transaction_metadata, Fields, StreamLimits, Wire};
use std::collections::BTreeSet;
use std::panic::{catch_unwind, AssertUnwindSafe};

fn limits() -> StreamLimits {
    StreamLimits { max_bytes: 100_000, max_slots: 8, max_updates: 256 }
}

fn safe<T>(f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).expect("private decoder panicked")
}

fn status<'a>(log: &'a [u8], return_data: Option<&'a [u8]>) -> Fields<'a> {
    let mut fields = vec![(3, Wire::Number(100)), (4, Wire::Number(95)), (6, Wire::Bytes(log))];
    if let Some(raw) = return_data { fields.push((14, Wire::Bytes(raw))); }
    Fields(fields)
}

#[test]
fn metadata_extreme_logs_and_return_data_are_fail_closed() {
    let mut valid_return = vec![0x0a, 0x20];
    valid_return.extend([1u8; 32]);
    valid_return.extend([0x12, 0x01, 0x42]);
    let good = safe(|| transaction_metadata::decode(&status(b"Program log: ok", Some(&valid_return)), 1, false, limits()));
    assert!(good.is_ok());

    let mut unique = BTreeSet::new();
    let mut rejected = 0;
    for i in 0..400u16 {
        let log = vec![0xff, i as u8, (i >> 8) as u8];
        let ret = vec![0x0a, 0x1f, i as u8, (i >> 8) as u8];
        let expected = if i % 2 == 0 {
            unique.insert(log.clone());
            (&log[..], None, "STREAM_TRANSACTION_LOG_MESSAGES")
        } else {
            unique.insert(ret.clone());
            (&b"ok"[..], Some(&ret[..]), "STREAM_PROTO_INVALID")
        };
        let result = safe(|| transaction_metadata::decode(&status(expected.0, expected.1), 1, false, limits()));
        let err = match result { Ok(_) => panic!("accepted malformed metadata"), Err(err) => err };
        assert!(err.0 == expected.2 || err.0 == "STREAM_TRANSACTION_RETURN_DATA");
        rejected += 1;
    }
    assert_eq!(rejected, 400);
    assert_eq!(unique.len(), 400);
}

#[test]
fn metadata_token_balance_duplicate_and_amount_bounds() {
    let valid = Fields(vec![(3, Wire::Number(100)), (4, Wire::Number(95))]);
    assert!(safe(|| transaction_metadata::decode(&valid, 1, false, limits())).is_ok());
    let token = |index: u8, amount: &[u8]| {
        let mut raw = vec![0x08, index, 0x12, 32];
        raw.extend([b'a'; 32]);
        raw.extend([0x1a, amount.len() as u8]);
        raw.extend(amount);
        Fields(vec![
            (3, Wire::Number(100)), (4, Wire::Number(95)),
            (7, Wire::Bytes(Box::leak(raw.into_boxed_slice()))),
        ])
    };
    let mut unique = BTreeSet::new();
    let mut rejected = 0;
    for i in 0..400u16 {
        let amount_a = format!("{}", i).into_bytes();
        let amount_b = format!("{}x", i).into_bytes();
        let first = token(0, &amount_a);
        let second = token(0, &amount_b);
        let mut values = vec![(3, Wire::Number(100)), (4, Wire::Number(95))];
        values.extend(first.0.into_iter().filter(|(n, _)| *n == 7));
        values.extend(second.0.into_iter().filter(|(n, _)| *n == 7));
        unique.insert(amount_a);
        let duplicate = Fields(values);
        let err = match safe(|| transaction_metadata::decode(&duplicate, 1, false, limits())) {
            Ok(_) => panic!("accepted duplicate token balance"), Err(err) => err
        };
        assert_eq!(err.0, "STREAM_TRANSACTION_TOKEN_BALANCES");
        rejected += 1;
    }
    assert_eq!(rejected, 400);
    assert_eq!(unique.len(), 400);
}

#[test]
fn transaction_message_truncation_and_instruction_shape_never_panics() {
    let header_raw = [0x08, 1, 0x10, 0, 0x18, 0];
    let instruction_raw = [0x08, 0, 0x12, 0, 0x1a, 0];
    let good = Fields(vec![
        (1, Wire::Bytes(&header_raw)),
        (2, Wire::Bytes(&[2; 32])),
        (3, Wire::Bytes(&[3; 32])),
        (4, Wire::Bytes(&instruction_raw)),
        (5, Wire::Number(0)),
    ]);
    let result = safe(|| transaction_message::decode(&good, limits()));
    assert!(result.is_ok());
    let mut unique = BTreeSet::new();
    let mut rejected = 0;
    for i in 0..400u16 {
        let bytes = Box::leak(vec![255, i as u8, (i >> 8) as u8].into_boxed_slice());
        unique.insert(bytes.to_vec());
        let malformed = Fields(vec![
            (1, Wire::Bytes(&header_raw)),
            (2, Wire::Bytes(&[2; 32])),
            (3, Wire::Bytes(&[3; 32])),
            (4, Wire::Bytes(bytes)),
        ]);
        let result = safe(|| transaction_message::decode(&malformed, limits()));
        assert!(result.is_err(), "accepted malformed transaction message {i}");
        rejected += 1;
    }
    assert_eq!(rejected, 400);
    assert_eq!(unique.len(), 400);
}

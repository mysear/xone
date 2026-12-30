//! Offline protobuf frame/unit mutation tests. No broker or socket is used.
use prost::Message;
use std::panic::{catch_unwind, AssertUnwindSafe};
use xone_domain::{wire, Snapshot};
use xone_kafka_transport::{decode_bootstrap, decode_frame, decode_unit, encode, encode_bootstrap, encode_frame, encode_unit, Assembler, Bootstrap, Cursor, Frame, Unit};
use xone_kafka_transport::checkpoint::{decode as decode_checkpoint, parse_manifest, Manifest, ManifestCursor, CODEC};
use sha2::{Digest, Sha256};

fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}

struct SplitMix64(u64);
impl SplitMix64 {
    fn new(seed: u64) -> Self { Self(seed) }
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

fn mutate(raw: &[u8], rng: &mut SplitMix64) -> Vec<u8> {
    let mut out = raw.to_vec();
    let index = |rng: &mut SplitMix64, len: usize| (rng.next() as usize) % len;
    let boundary = |rng: &mut SplitMix64, len: usize| (rng.next() as usize) % (len + 1);
    match rng.next() % 7 {
        0 if !out.is_empty() => { let i = index(rng, out.len()); out[i] ^= 1 << (rng.next() as u8 % 8); }
        1 if !out.is_empty() => { let i = index(rng, out.len()); out[i] = rng.next() as u8; }
        2 if !out.is_empty() => { let i = index(rng, out.len()); let n = 1 + (rng.next() as usize % (out.len() - i)); out.drain(i..i + n); }
        3 => { let i = boundary(rng, out.len()); let n = 1 + (rng.next() as usize % 8); let bytes = (0..n).map(|_| rng.next() as u8).collect::<Vec<_>>(); out.splice(i..i, bytes); }
        4 => out.truncate(boundary(rng, out.len())),
        5 if !out.is_empty() => { let start = index(rng, out.len()); let n = 1 + (rng.next() as usize % (out.len() - start)); let bytes = out[start..start + n].to_vec(); let i = boundary(rng, out.len()); out.splice(i..i, bytes); }
        6 if out.len() > 1 => { let a = index(rng, out.len()); let b = index(rng, out.len()); if a != b { out.swap(a, b); } }
        _ => {}
    }
    out
}

fn rechunk(frames: &[Frame], chunk_bytes: usize) -> Vec<Frame> {
    let payload = frames[1..frames.len() - 1]
        .iter()
        .flat_map(|frame| hex::decode(&frame.data_hex).unwrap())
        .collect::<Vec<_>>();
    let count = payload.len().div_ceil(chunk_bytes) as u32;
    let mut begin = frames[0].clone();
    begin.chunk_count = count;
    begin.chunk_index = 0;
    begin.data_hex.clear();
    let mut out = vec![begin.clone()];
    for (index, part) in payload.chunks(chunk_bytes).enumerate() {
        let mut frame = begin.clone();
        frame.kind = "CHUNK".into();
        frame.chunk_index = index as u32;
        frame.data_hex = hex::encode(part);
        out.push(frame);
    }
    let mut commit = begin;
    commit.kind = "COMMIT".into();
    out.push(commit);
    out
}

#[test]
fn unit_mutations_never_panic_or_allocate_from_untrusted_lengths() {
    let unit = Unit { normalized_facts: None, kind: "ONLINE_BASELINE_COMMIT".into(), snapshot: baseline() };
    let bytes = encode_unit(&unit).unwrap();
    let mut parsed = 0usize;
    let mut ok = 0usize;
    let mut err = 0usize;
    let mut changed = 0usize;
    let mut rng = SplitMix64::new(0x243f6a8885a308d3);
    for i in 0..1000usize {
        let raw = mutate(&bytes, &mut rng);
        if wire::JournalUnit::decode(raw.as_slice()).is_ok() { parsed += 1; }
        let result = catch_unwind(AssertUnwindSafe(|| decode_unit(&raw)));
        assert!(result.is_ok(), "panic index={i} seed={:x} bytes={}", 0x243f6a8885a308d3u64, hex::encode(raw));
        match result.unwrap() {
            Ok(value) => {
                ok += 1;
                if encode_unit(&value).unwrap() != bytes { changed += 1; }
                let canonical = encode_unit(&value).unwrap();
                let round = decode_unit(&canonical).unwrap();
                assert_eq!(round.kind, value.kind);
                assert_eq!(round.snapshot, value.snapshot);
            }
            Err(_) => err += 1,
        }
    }
    eprintln!("unit mutation total=1000 parsed={parsed} success={ok} errors={err} changed_validated={changed}");
}

#[test]
fn frame_mutations_are_offline_and_panic_free() {
    let snapshot = baseline();
    let frame: Frame = encode(&Unit { normalized_facts: None, kind: "ONLINE_BASELINE_COMMIT".into(), snapshot }, 1024).unwrap().into_iter().nth(1).unwrap();
    let bytes = encode_frame(&frame).unwrap();
    let mut parsed = 0usize;
    let mut errors = 0usize;
    let mut changed = 0usize;
    let mut rng = SplitMix64::new(0x13198a2e03707344);
    for i in 0..500usize {
        let raw = mutate(&bytes, &mut rng);
        if wire::JournalFrame::decode(raw.as_slice()).is_ok() { parsed += 1; }
        let result = catch_unwind(AssertUnwindSafe(|| decode_frame(&raw)));
        assert!(result.is_ok(), "frame panic index={i} bytes={}", hex::encode(raw));
        match result.unwrap() {
            Ok(value) => {
                if encode_frame(&value).unwrap() != bytes { changed += 1; }
                let canonical = encode_frame(&value).unwrap();
                let round = decode_frame(&canonical).unwrap();
                assert_eq!(round.kind, value.kind);
                assert_eq!(round.reference, value.reference);
                assert_eq!(round.data_hex, value.data_hex);
            }
            Err(_) => errors += 1,
        }
    }
    eprintln!("frame mutation total=500 parsed={parsed} errors={errors} changed_validated={changed}");
}

#[test]
fn checkpoint_bootstrap_mutations_are_offline_and_panic_free() {
    let bootstrap = Bootstrap { snapshot: baseline(), cursor: Cursor {
        topic: "canonical.offline".into(), partition: 0, offset: 7,
    }};
    let bytes = encode_bootstrap(&bootstrap).unwrap();
    let mut parsed = 0usize;
    let mut successes = 0usize;
    let mut errors = 0usize;
    let mut changed = 0usize;
    let mut rng = SplitMix64::new(0xa4093822299f31d0);
    for i in 0..500usize {
        let raw = mutate(&bytes, &mut rng);
        if wire::OwnerBootstrap::decode(raw.as_slice()).is_ok() { parsed += 1; }
        let result = catch_unwind(AssertUnwindSafe(|| decode_bootstrap(&raw)));
        assert!(result.is_ok(), "bootstrap panic index={i} seed={:x} bytes={}", 0xa4093822299f31d0u64, hex::encode(&raw));
        match result.unwrap() {
            Ok(value) => {
                successes += 1;
                if encode_bootstrap(&value).unwrap() != bytes { changed += 1; }
                let canonical = encode_bootstrap(&value).unwrap();
                let round = decode_bootstrap(&canonical).unwrap();
                assert_eq!(round.snapshot, value.snapshot);
                assert_eq!(round.cursor.topic, value.cursor.topic);
                assert_eq!(round.cursor.partition, value.cursor.partition);
                assert_eq!(round.cursor.offset, value.cursor.offset);
            }
            Err(_) => errors += 1,
        }
    }
    eprintln!("bootstrap mutation total=500 parsed={parsed} success={successes} errors={errors} changed_validated={changed}");
}

#[test]
fn checkpoint_manifest_fields_truncation_duplicates_and_digest_mutations_reject() {
    let bootstrap = Bootstrap { snapshot: baseline(), cursor: Cursor { topic: "canonical.offline".into(), partition: 0, offset: 7 } };
    let payload = encode_bootstrap(&bootstrap).unwrap();
    let manifest = Manifest {
        schema_version: 2, codec: CODEC.into(), reference: bootstrap.snapshot.reference.clone(),
        cursor: ManifestCursor { topic: bootstrap.cursor.topic.clone(), partition: 0, next_offset: "7".into() },
        payload: "bootstrap.pb".into(), sha256: hex::encode(Sha256::digest(&payload)), size: payload.len() as u64,
        shard_sha256: String::new(),
    };
    let good = serde_json::to_vec(&manifest).unwrap();
    let expected = hex::encode(Sha256::digest(&good));
    assert!(parse_manifest(&good, &expected, 8 << 20).is_ok());
    assert!(decode_checkpoint(&good, &payload, &expected, 8 << 20).is_ok());
    let mut cases = Vec::new();
    for (name, mut m) in [
        ("schema", manifest.clone()), ("codec", manifest.clone()), ("reference", manifest.clone()),
        ("cursor", manifest.clone()), ("payload", manifest.clone()), ("sha", manifest.clone()),
        ("size", manifest.clone()), ("shard", manifest.clone()),
    ] {
        match name {
            "schema" => m.schema_version = 99,
            "codec" => m.codec = "bad".into(),
            "reference" => m.reference.schema_version = 99,
            "cursor" => m.cursor.partition = 1,
            "payload" => m.payload = "evil.pb".into(),
            "sha" => m.sha256 = "0".repeat(64),
            "size" => m.size = u64::MAX,
            "shard" => m.shard_sha256 = "0".repeat(64),
            _ => unreachable!(),
        }
        cases.push((name, serde_json::to_vec(&m).unwrap()));
    }
    let mut topic = manifest.clone(); topic.cursor.topic.clear();
    cases.push(("cursor-topic", serde_json::to_vec(&topic).unwrap()));
    let mut offset = manifest.clone(); offset.cursor.next_offset = "0".into();
    cases.push(("cursor-offset", serde_json::to_vec(&offset).unwrap()));
    let mut noncanonical = manifest.clone(); noncanonical.cursor.next_offset = "07".into();
    cases.push(("cursor-offset-format", serde_json::to_vec(&noncanonical).unwrap()));
    let mut partition = manifest.clone(); partition.cursor.partition = -1;
    cases.push(("cursor-negative-partition", serde_json::to_vec(&partition).unwrap()));
    cases.push(("truncated", good[..good.len() / 2].to_vec()));
    let duplicate = format!("{},\"size\":{}", String::from_utf8(good[..good.len() - 1].to_vec()).unwrap(), manifest.size);
    cases.push(("duplicate-key", duplicate.into_bytes()));
    for (name, raw) in cases {
        let digest = hex::encode(Sha256::digest(&raw));
        let result = catch_unwind(AssertUnwindSafe(|| parse_manifest(&raw, &digest, 8 << 20)));
        assert!(result.is_ok(), "manifest mutation panicked: {name}");
        if name != "reference" {
            assert!(result.unwrap().is_err(), "manifest mutation accepted: {name}");
        }
        let result = catch_unwind(AssertUnwindSafe(|| decode_checkpoint(&raw, &payload, &digest, 8 << 20)));
        assert!(result.is_ok() && result.unwrap().is_err(), "checkpoint mutation accepted: {name}");
    }
    let mut changed_bootstrap = bootstrap.clone();
    changed_bootstrap.snapshot.source = "X".repeat(changed_bootstrap.snapshot.source.len());
    let bad_payload = encode_bootstrap(&changed_bootstrap).unwrap();
    assert_eq!(bad_payload.len(), payload.len(), "checkpoint digest mutation must preserve payload size");
    let result = catch_unwind(AssertUnwindSafe(|| decode_checkpoint(&good, &bad_payload, &expected, 8 << 20)));
    assert!(result.is_ok() && result.unwrap().is_err(), "payload digest mutation accepted");
    let wrong_manifest_digest = "0".repeat(64);
    let result = catch_unwind(AssertUnwindSafe(|| parse_manifest(&good, &wrong_manifest_digest, 8 << 20)));
    assert!(result.is_ok() && result.unwrap().is_err(), "manifest summary mismatch accepted");
    let result = catch_unwind(AssertUnwindSafe(|| decode_checkpoint(&good, &payload, &wrong_manifest_digest, 8 << 20)));
    assert!(result.is_ok() && result.unwrap().is_err(), "decode accepted wrong manifest summary");
}

#[test]
fn assembler_rejects_structurally_mutated_frames_without_panic() {
    let unit = Unit { normalized_facts: None, kind: "ONLINE_BASELINE_COMMIT".into(), snapshot: baseline() };
    let frames = encode(&unit, 1024).unwrap();
    let mut errors = 0usize;
    for i in 0..500usize {
        let mut frame = frames[0].clone();
        match i % 5 {
            0 => frame.payload_bytes = u64::MAX,
            1 => frame.chunk_count = u32::MAX,
            2 => frame.kind = "UNKNOWN".into(),
            3 => frame.data_hex = "zz".into(),
            _ => frame.chunk_index = u32::MAX,
        }
        let result = catch_unwind(AssertUnwindSafe(|| {
            let mut assembler = Assembler::new(8 << 20);
            assembler.push(frame)
        }));
        assert!(result.is_ok(), "assembler panic index={i}");
        if result.unwrap().is_err() { errors += 1; }
    }
    assert_eq!(errors, 500, "a structurally invalid frame was accepted");
    eprintln!("assembler mutation total=500 errors={errors}");
}

#[derive(Debug, PartialEq, Eq)]
enum RefStep { Err, None, Some(Vec<u8>) }

fn reference_steps(sequence: &[Frame], max_bytes: usize) -> Vec<RefStep> {
    let mut begin: Option<Frame> = None;
    let mut bytes = Vec::new();
    let mut next = 0u32;
    let mut out = Vec::with_capacity(sequence.len());
    for frame in sequence {
        let mut error = false;
        if frame.schema_version != 1 || frame.payload_bytes == 0 || frame.payload_bytes > max_bytes as u64 || frame.chunk_count == 0 || frame.chunk_count > 65536 { error = true; }
        if !error && frame.kind == "BEGIN" {
            if begin.is_some() || !frame.data_hex.is_empty() || frame.chunk_index != 0 { error = true; }
            else { begin = Some(frame.clone()); bytes.clear(); next = 0; out.push(RefStep::None); continue; }
        }
        if !error {
            let b = match begin.as_ref() { Some(v) => v, None => { error = true; &*frame } };
            if !error && (frame.unit_id != b.unit_id || frame.reference != b.reference || frame.payload_sha256 != b.payload_sha256 || frame.payload_bytes != b.payload_bytes || frame.chunk_count != b.chunk_count) { error = true; }
            if !error && frame.kind == "CHUNK" {
                match hex::decode(&frame.data_hex) {
                    Ok(raw) if frame.chunk_index == next && next < frame.chunk_count && !raw.is_empty() && bytes.len() + raw.len() <= frame.payload_bytes as usize => { bytes.extend(raw); next += 1; out.push(RefStep::None); continue; }
                    _ => error = true,
                }
            } else if !error && frame.kind == "COMMIT" {
                if next == frame.chunk_count && bytes.len() == frame.payload_bytes as usize && frame.data_hex.is_empty() && hex::encode(Sha256::digest(&bytes)) == frame.payload_sha256 {
                    let payload = bytes.clone();
                    if wire::JournalUnit::decode(payload.as_slice()).is_ok() { out.push(RefStep::Some(payload)); begin = None; bytes.clear(); next = 0; continue; }
                }
                error = true;
            } else if !error { error = true; }
        }
        if error { begin = None; bytes.clear(); next = 0; out.push(RefStep::Err); }
    }
    out
}

fn check_sequence(sequence: &[Frame], max_bytes: usize, label: &str) {
    let expected = reference_steps(sequence, max_bytes);
    assert_eq!(expected.len(), sequence.len());
    let mut assembler = Assembler::new(max_bytes);
    for (i, frame) in sequence.iter().cloned().enumerate() {
        let actual = match catch_unwind(AssertUnwindSafe(|| assembler.push(frame))) {
            Ok(Ok(None)) => RefStep::None,
            Ok(Ok(Some(unit))) => RefStep::Some(encode_unit(&unit).unwrap()),
            Ok(Err(_)) => RefStep::Err,
            Err(_) => panic!("assembler panic label={label} frame={i}"),
        };
        assert_eq!(actual, expected[i], "step mismatch label={label} frame={i}");
    }
}

fn one_sequence_defect(mut valid: Vec<Frame>, other: &[Frame], category: usize) -> Vec<Frame> {
    let chunks = valid.len() - 2;
    let k = category % chunks;
    match category % 22 {
        0 => { valid.remove(1 + k); }
        1 => { valid.insert(1 + k, valid[1 + k].clone()); }
        2 => { let j = 1 + ((k + 1) % chunks); valid.swap(1 + k, j); }
        3 => valid.insert(1, other[0].clone()),
        4 => valid.insert(1, other[1].clone()),
        5 => valid.insert(1, other.last().unwrap().clone()),
        6 => { valid = valid[1..].to_vec(); }
        7 => { valid.pop(); }
        8 => valid.insert(1, valid[0].clone()),
        9 => valid.insert(1, valid.last().unwrap().clone()),
        10 => valid.last_mut().unwrap().data_hex = "01".into(),
        11 => valid[0].data_hex = "01".into(),
        12 => valid[1].chunk_index = u32::MAX,
        13 => valid[0].chunk_count = valid[0].chunk_count.saturating_add(1),
        14 => valid[0].payload_bytes = valid[0].payload_bytes.saturating_add(1),
        15 => valid[0].payload_bytes = valid[0].payload_bytes.saturating_sub(1),
        16 => for frame in &mut valid { frame.payload_sha256 = "00".repeat(32); },
        17 => valid[0].unit_id.push('x'),
        18 => valid[0].reference.journal_seq += 1,
        19 => valid[1].data_hex.clear(),
        20 => { let mut raw = hex::decode(&valid[1].data_hex).unwrap(); raw[0] ^= 1; valid[1].data_hex = hex::encode(raw); }
        21 => valid[0].payload_bytes = (8 << 20) as u64 + 1,
        _ => unreachable!(),
    }
    valid
}

#[test]
fn assembler_random_sequences_match_reference_state_machine() {
    let mut legal = 0usize;
    let mut unique = std::collections::HashSet::new();
    for n in 0..350usize {
        let mut unit = Unit { normalized_facts: None, kind: ["ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_COMMIT", "REORG_BEGIN", "ONLINE_SCOPE_REVOKED"][n % 5].into(), snapshot: baseline() };
        unit.snapshot.reference.journal_seq = n as u64 + 1;
        let chunk = [1usize, 17, 257, 1024, 2048, 3072, 4096][n % 7];
        let frames = rechunk(&encode(&unit, 1024).unwrap(), chunk);
        let key = frames.iter().map(|f| encode_frame(f).unwrap()).collect::<Vec<_>>();
        assert!(unique.insert(key), "legal sequence duplicated at {n}");
        check_sequence(&frames, 8 << 20, "legal");
        legal += 1;
    }
    assert_eq!(legal, 350);

    let base = Unit { normalized_facts: None, kind: "ONLINE_BASELINE_COMMIT".into(), snapshot: baseline() };
    let mut counts = std::collections::BTreeMap::new();
    let mut unique = std::collections::BTreeMap::<String, std::collections::HashSet<Vec<Vec<u8>>>>::new();
    let mut run = |label: &str, sequence: Vec<Frame>| {
        check_sequence(&sequence, 8 << 20, label);
        let key = sequence.iter().map(|frame| encode_frame(frame).unwrap()).collect::<Vec<_>>();
        unique.entry(label.to_owned()).or_default().insert(key);
        *counts.entry(label.to_owned()).or_insert(0usize) += 1;
    };
    for n in 0..75usize {
        // Make every category's samples distinct by varying the valid unit,
        // journal sequence, kind and chunk size before applying one defect.
        let mut varying = base.clone();
        varying.kind = ["ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_COMMIT", "REORG_BEGIN"][n % 4].into();
        varying.snapshot.reference.journal_seq = 10_000 + n as u64;
        let varied = rechunk(&encode(&varying, 1024).unwrap(), [1usize, 17, 257, 1024, 2048, 3072, 4096][n % 7]);
        let mut other_varying = varying.clone();
        other_varying.snapshot.reference.journal_seq += 1_000_000;
        let other_varied = encode(&other_varying, 1024).unwrap();
        let varied_chunks = varied.len() - 2;
        let k = n % varied_chunks;
        let mut s = varied.clone(); s.remove(1 + k); run("missing_chunk", s);
        let mut s = varied.clone(); s.insert(1 + k, varied[1 + k].clone()); run("duplicate_chunk", s);
        let mut s = varied.clone(); let j = 1 + ((k + 1) % varied_chunks); s.swap(1 + k, j); run("swap_chunks", s);
        let mut s = varied.clone(); s.insert(1, other_varied[0].clone()); run("insert_begin", s);
        let mut s = varied.clone(); s.insert(1, other_varied[1].clone()); run("insert_chunk", s);
        let mut s = varied.clone(); s.insert(1, other_varied.last().unwrap().clone()); run("insert_commit", s);
        let s = varied[1..].to_vec(); run("missing_begin", s);
        let s = varied[..varied.len()-1].to_vec(); run("missing_commit", s);
        let mut s = varied.clone(); s.insert(1, varied[0].clone()); run("duplicate_begin", s);
        let mut s = varied.clone(); s.insert(1, varied.last().unwrap().clone()); run("early_commit", s);
        let mut s = varied.clone(); s.last_mut().unwrap().data_hex = "01".into(); run("commit_data", s);
        let mut s = varied.clone(); s[0].data_hex = "01".into(); run("begin_data", s);
        let mut s = varied.clone(); s[1].chunk_index = u32::MAX; run("chunk_index", s);
        let mut s = varied.clone(); s[0].chunk_count = s[0].chunk_count.saturating_add(1); run("chunk_count", s);
        let mut s = varied.clone(); s[0].payload_bytes = s[0].payload_bytes.saturating_add(1); run("payload_plus", s);
        let mut s = varied.clone(); s[0].payload_bytes = s[0].payload_bytes.saturating_sub(1); run("payload_minus", s);
        let mut s = varied.clone(); for frame in &mut s { frame.payload_sha256 = "00".repeat(32); } run("sha", s);
        let mut s = varied.clone(); s[0].unit_id.push('x'); run("unit_id", s);
        let mut s = varied.clone(); s[0].reference.journal_seq += 1; run("reference", s);
        let mut s = varied.clone(); s[1].data_hex.clear(); run("empty_block", s);
        let mut s = varied.clone(); let mut raw = hex::decode(&s[1].data_hex).unwrap(); raw[0] ^= 1; s[1].data_hex = hex::encode(raw); run("byte_change", s);
        let mut s = varied.clone(); s[0].payload_bytes = (8 << 20) as u64 + 1; run("over_max", s);
    }
    for (label, count) in &counts {
        assert!(*count >= 50, "category {label} count {count}");
        let distinct = unique[label].len();
        assert!(distinct >= 50, "category {label} has only {distinct} distinct sequences");
    }
    assert!(counts.len() >= 20, "only {} categories", counts.len());
    eprintln!("assembler categories={counts:?} total={}", counts.values().sum::<usize>());

    let mut recovery = Assembler::new(8 << 20);
    for n in 0..100usize {
        let mut unit = base.clone();
        unit.snapshot.reference.journal_seq = 50_000 + n as u64;
        let valid_segment = encode(&unit, 1024).unwrap();
        let mut other_unit = unit.clone();
        other_unit.snapshot.reference.journal_seq += 1_000_000;
        let other_segment = encode(&other_unit, 1024).unwrap();
        let category = if n / 2 % 22 == 7 { 8 } else { n / 2 % 22 };
        let mut sequence = if n % 2 == 0 { valid_segment } else { one_sequence_defect(valid_segment, &other_segment, category) };
        if n % 2 == 1 {
            let mut terminator = sequence.last().cloned().unwrap();
            terminator.kind = "COMMIT".into();
            terminator.data_hex = "01".into();
            terminator.chunk_index = u32::MAX;
            sequence.push(terminator);
        }
        let expected = reference_steps(&sequence, 8 << 20);
        for (index, frame) in sequence.into_iter().enumerate() {
            let actual = match catch_unwind(AssertUnwindSafe(|| recovery.push(frame))) {
                Ok(Ok(None)) => RefStep::None,
                Ok(Ok(Some(unit))) => RefStep::Some(encode_unit(&unit).unwrap()),
                Ok(Err(_)) => RefStep::Err,
                Err(_) => panic!("recovery assembler panic segment={n} frame={index}"),
            };
            assert_eq!(actual, expected[index], "recovery step mismatch segment={n} frame={index}");
        }
    }
}

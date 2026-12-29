mod wire_support;
// Field numbers and scalar kinds below are copied from state.proto lines 805-818.
use prost::Message;
use wire_support::*;
use xone_domain::{
    meteora::{BinArray, BitmapExtension, MeteoraState},
    meteora_token2022::Token2022State,
    wire, Pool,
};

fn bin(a: &BinArray) -> Vec<u8> {
    let mut o = field_string(1, &a.address);
    if a.index != 0 {
        o.extend(field_sint64(2, a.index));
    }
    o.extend(field_bytes(3, &hex_bytes(&a.data)));
    o
}
fn token2022(s: &Token2022State) -> Vec<u8> {
    let mut o = field_string(1, &s.programdata);
    if s.deployed_slot != 0 {
        o.extend(field_varint(2, s.deployed_slot));
    }
    o.extend(field_bytes(3, &hex_bytes(&s.program_code_sha256)));
    if s.bank_epoch != 0 {
        o.extend(field_varint(4, s.bank_epoch));
    }
    o.extend(field_bytes(5, &hex_bytes(&s.mint_data)));
    o.extend(field_bytes(6, &hex_bytes(&s.vault_data)));
    o
}
fn bitmap(s: &BitmapExtension) -> Vec<u8> {
    let mut o = field_string(1, &s.address);
    o.extend(field_bytes(2, &hex_bytes(&s.data)));
    o
}
fn encode(s: &MeteoraState) -> Vec<u8> {
    let mut o = field_string(1, &s.programdata);
    o.extend(field_bytes(2, &hex_bytes(&s.program_code_sha256)));
    if s.deployed_slot != 0 {
        o.extend(field_varint(3, s.deployed_slot));
    }
    o.extend(field_bytes(4, &hex_bytes(&s.token_program_code_sha256)));
    if s.slot != 0 {
        o.extend(field_varint(5, s.slot));
    }
    if s.timestamp != 0 {
        o.extend(field_varint(6, s.timestamp));
    }
    o.extend(field_bytes(7, &hex_bytes(&s.pair_data)));
    o.extend(field_bytes(8, &hex_bytes(&s.oracle_data)));
    for a in &s.bin_arrays {
        o.extend(field_message(9, &bin(a)));
    }
    if s.raw_vault0 != 0 {
        o.extend(field_varint(10, s.raw_vault0));
    }
    if s.raw_vault1 != 0 {
        o.extend(field_varint(11, s.raw_vault1));
    }
    if s.max_steps != 0 {
        o.extend(field_varint(12, s.max_steps as u64));
    }
    if s.derived {
        o.extend(field_varint(13, 1));
    }
    if let Some(b) = &s.bitmap_extension {
        o.extend(field_message(20, &bitmap(b)));
    }
    if let Some(t) = &s.token2022 {
        o.extend(field_message(21, &token2022(t)));
    }
    o
}
fn random_hex(rng: &mut SplitMix64, width: usize, seed: u64) -> String {
    if seed == 0 {
        return "00".repeat(width);
    }
    hex::encode(rng.bytes(width))
}
fn sample() -> MeteoraState {
    let v: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/meteora-mm-edge.json")).unwrap();
    serde_json::from_value(v["cases"][0]["pool"]["meteora"].clone()).unwrap()
}
fn token_sample() -> Token2022State {
    let v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-token2022-execution-bank.json"
    ))
    .unwrap();
    serde_json::from_value(v["cases"][0]["pool"]["meteora"]["token2022"].clone()).unwrap()
}

#[test]
fn meteora_proto_is_independently_field_numbered_in_both_directions() {
    let base = sample();
    let t2022 = token_sample();
    for seed in 0..200u64 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95));
        let mut s = base.clone();
        s.programdata = rng.text("programdata");
        s.program_code_sha256 = random_hex(&mut rng, 32, seed);
        s.token_program_code_sha256 = rng.hex(32);
        s.deployed_slot = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        s.slot = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        s.timestamp = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        s.pair_data = random_hex(&mut rng, base.pair_data.len() / 2, seed);
        s.oracle_data = random_hex(&mut rng, base.oracle_data.len() / 2, seed);
        s.raw_vault0 = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        s.raw_vault1 = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        s.max_steps = if seed == 199 {
            u32::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next() as u32
        };
        s.derived = seed != 0 && rng.next() & 1 == 1;
        let count = (rng.next() % 7) as usize;
        s.bin_arrays = (0..count)
            .map(|i| BinArray {
                address: rng.text(&format!("bin{i}")),
                index: match (seed, i) {
                    (0, 0) => i64::MIN,
                    (1, 0) => i64::MAX,
                    (2, 0) => 1i64 << 40,
                    (3, 0) => -(1i64 << 40),
                    _ => rng.next() as i64,
                },
                data: rng.hex(base.bin_arrays.first().map_or(0, |b| b.data.len()) / 2),
            })
            .collect();
        let mut token = t2022.clone();
        token.programdata = rng.text("token2022");
        token.deployed_slot = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        token.bank_epoch = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        token.program_code_sha256 = rng.hex(t2022.program_code_sha256.len() / 2);
        token.mint_data = rng.hex(t2022.mint_data.len() / 2);
        token.vault_data = rng.hex(t2022.vault_data.len() / 2);
        let bitmap_state = BitmapExtension {
            address: rng.text("bitmap"),
            data: rng.hex(1576),
        };
        match seed % 4 {
            0 => {
                s.token2022 = None;
                s.bitmap_extension = None;
            }
            1 => {
                s.token2022 = Some(token);
                s.bitmap_extension = None;
            }
            2 => {
                s.token2022 = None;
                s.bitmap_extension = Some(bitmap_state);
            }
            _ => {
                s.token2022 = Some(token);
                s.bitmap_extension = Some(bitmap_state);
            }
        }
        let generated = s.to_proto().unwrap().encode_to_vec();
        let independent = encode(&s);
        assert_eq!(generated, independent, "seed {seed}");
        assert_eq!(
            decode_fields(&generated),
            decode_fields(&independent),
            "independent field decode seed {seed}"
        );
        let fields = decode_fields(&independent);
        assert_eq!(field(&fields, 9).len(), s.bin_arrays.len(), "seed {seed}");
        let got =
            MeteoraState::from_proto(wire::MeteoraState::decode(independent.as_slice()).unwrap())
                .unwrap();
        assert_eq!(got, s, "seed {seed}");
    }
}

#[test]
fn meteora_accepts_short_state_bytes_and_unknown_wire_fields() {
    let s = sample();
    let mut p = wire::MeteoraState::decode(encode(&s).as_slice()).unwrap();
    p.pair_data.pop();
    let got = MeteoraState::from_proto(p).unwrap();
    assert_eq!(got.pair_data.len(), s.pair_data.len() - 2);
    let mut bytes = encode(&s);
    bytes.extend(field_bytes(99, b"future"));
    assert!(wire::MeteoraState::decode(bytes.as_slice()).is_ok());
}

#[test]
fn meteora_duplicate_and_short_bytes_are_accepted_by_from_proto() {
    let s = sample();
    let mut bytes = encode(&s);
    bytes.extend(field_bytes(7, &[0x42]));
    let got =
        MeteoraState::from_proto(wire::MeteoraState::decode(bytes.as_slice()).unwrap()).unwrap();
    assert_eq!(got.pair_data, "42");
}

#[test]
fn meteora_missing_non_optional_proto_fields_use_prost_defaults() {
    let got = MeteoraState::from_proto(wire::MeteoraState::default()).unwrap();
    assert!(got.programdata.is_empty());
    assert_eq!(got.max_steps, 0);
    assert!(!got.derived);
}

#[test]
fn meteora_fixtures_cover_optional_token2022_and_bitmap_profiles() {
    let _: Pool = serde_json::from_value(
        serde_json::from_str::<serde_json::Value>(include_str!(
            "../../../test/contracts/meteora-mm-edge.json"
        ))
        .unwrap()["cases"][0]["pool"]
            .clone(),
    )
    .unwrap();
    assert!(!token_sample().mint_data.is_empty());
}

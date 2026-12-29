mod wire_support;
// Field numbers and scalar kinds below are copied from state.proto lines 820-833.
use prost::Message;
use wire_support::*;
use xone_domain::{
    pump::{Account, PumpState},
    wire, Pool,
};

fn account(a: &Account) -> Vec<u8> {
    let mut o = field_string(1, &a.address);
    o.extend(field_string(2, &a.owner));
    if a.lamports != 0 {
        o.extend(field_varint(3, a.lamports));
    }
    let data = hex_bytes(&a.data);
    if !data.is_empty() {
        o.extend(field_bytes(4, &data));
    }
    o
}
fn encode(s: &PumpState) -> Vec<u8> {
    let mut o = field_string(1, &s.programdata);
    if s.deployed_slot != 0 {
        o.extend(field_varint(2, s.deployed_slot));
    }
    o.extend(field_bytes(3, &hex_bytes(&s.program_code_sha256)));
    o.extend(field_string(4, &s.fee_programdata));
    if s.fee_deployed_slot != 0 {
        o.extend(field_varint(5, s.fee_deployed_slot));
    }
    o.extend(field_bytes(6, &hex_bytes(&s.fee_program_code_sha256)));
    o.extend(field_bytes(7, &hex_bytes(&s.token_program_code_sha256)));
    if s.slot != 0 {
        o.extend(field_varint(8, s.slot));
    }
    if s.timestamp != 0 {
        o.extend(field_varint(9, s.timestamp));
    }
    o.extend(field_string(10, &s.user));
    o.extend(field_string(11, &s.vault));
    o.extend(field_string(12, &s.creator_vault));
    o.extend(field_string(13, &s.fee_recipient));
    o.extend(field_string(14, &s.buyback_recipient));
    for a in &s.accounts {
        o.extend(field_message(15, &account(a)));
    }
    if s.derived {
        o.extend(field_varint(16, 1));
    }
    o
}
fn tweak_fee_tiers(s: &mut PumpState, seed: u64) {
    let Ok(fee_id) = PumpState::fee_id() else {
        return;
    };
    let position = s
        .accounts
        .iter()
        .position(|a| a.address == fee_id)
        .or_else(|| if s.accounts.is_empty() { None } else { Some(0) });
    let account = position.and_then(|i| s.accounts.get_mut(i));
    let Some(account) = account else { return };
    let mut data = hex_bytes(&account.data);
    if data.len() < 69 {
        return;
    }
    let count = u32::from_le_bytes(data[65..69].try_into().unwrap()) as usize;
    for tier in 0..count {
        let offset = 69 + tier * 40;
        if offset + 40 > data.len() {
            break;
        }
        for byte in [0usize, 8, 16, 24, 32] {
            data[offset + byte] ^= (seed as u8).wrapping_add((tier + byte) as u8 + 1);
        }
    }
    account.data = hex::encode(data);
}
fn sample(path: &str, index: usize) -> PumpState {
    let v: serde_json::Value = serde_json::from_str(match path {
        "amm" => include_str!("../../../test/contracts/pump-amm-sell-target.json"),
        _ => include_str!("../../../test/contracts/pump-exact-out.json"),
    })
    .unwrap();
    serde_json::from_value(v["cases"][index]["pool"]["pump"].clone()).unwrap()
}
fn pool_sample(path: &str, index: usize) -> Pool {
    let v: serde_json::Value = serde_json::from_str(match path {
        "amm" => include_str!("../../../test/contracts/pump-amm-sell-target.json"),
        _ => include_str!("../../../test/contracts/pump-exact-out.json"),
    })
    .unwrap();
    serde_json::from_value(v["cases"][index]["pool"].clone()).unwrap()
}

#[test]
fn pump_bonding_and_amm_proto_are_independently_field_numbered() {
    for (kind, index) in [("bonding", 0usize), ("amm", 0usize)] {
        let base = sample(kind, index);
        for seed in 0..200u64 {
            let mut rng = SplitMix64::new(seed.wrapping_mul(0x243f_6a88_85a3_08d3));
            let mut s = base.clone();
            let scalar = |rng: &mut SplitMix64, seed: u64| {
                if seed == 0 {
                    0
                } else if seed == 1 {
                    (1u64 << 32) + rng.next() % 1000
                } else if seed == 199 {
                    u64::MAX
                } else {
                    rng.next()
                }
            };
            s.programdata = rng.text("programdata");
            s.fee_programdata = rng.text("fee_programdata");
            s.program_code_sha256 = rng.hex(32);
            s.fee_program_code_sha256 = rng.hex(32);
            s.token_program_code_sha256 = rng.hex(32);
            s.deployed_slot = scalar(&mut rng, seed);
            s.fee_deployed_slot = scalar(&mut rng, seed);
            s.slot = scalar(&mut rng, seed);
            s.timestamp = scalar(&mut rng, seed);
            s.user = rng.text("user");
            s.vault = rng.text("vault");
            s.creator_vault = rng.text("creator");
            s.fee_recipient = rng.text("fee_recipient");
            s.buyback_recipient = rng.text("buyback");
            s.derived = seed != 0 && rng.next() & 1 == 1;
            let count = (rng.next() % (base.accounts.len() as u64 + 1)) as usize;
            s.accounts = base
                .accounts
                .iter()
                .take(count)
                .enumerate()
                .map(|(i, a)| Account {
                    address: rng.text(&format!("account{i}")),
                    owner: rng.text(&format!("owner{i}")),
                    lamports: scalar(&mut rng, seed),
                    data: rng.hex(a.data.len() / 2),
                })
                .collect();
            // The fee-config account carries every bonding/AMM fee tier. This
            // mutation is encoding-only and deliberately does not call validate.
            tweak_fee_tiers(&mut s, seed);
            let generated = s.to_proto().unwrap().encode_to_vec();
            let independent = encode(&s);
            assert_eq!(generated, independent, "{kind} seed {seed}");
            assert_eq!(
                decode_fields(&generated),
                decode_fields(&independent),
                "independent field decode {kind} seed {seed}"
            );
            let fields = decode_fields(&independent);
            assert_eq!(
                field(&fields, 15).len(),
                s.accounts.len(),
                "{kind} seed {seed}"
            );
            let got =
                PumpState::from_proto(wire::PumpState::decode(independent.as_slice()).unwrap())
                    .unwrap();
            assert_eq!(got, s, "{kind} seed {seed}");
        }
    }
}

#[test]
fn pump_wire_rejects_malformed_hex_before_encoding_and_preserves_unknown_fields() {
    let mut s = sample("bonding", 0);
    s.program_code_sha256 = "zz".into();
    assert_eq!(s.to_proto().unwrap_err().0, "PUMP_CODE");
    let s = sample("amm", 0);
    let mut bytes = encode(&s);
    bytes.extend(field_varint(99, 7));
    assert!(wire::PumpState::decode(bytes.as_slice()).is_ok());
}

#[test]
fn pump_duplicate_scalar_uses_prost_last_value_behavior() {
    let s = sample("bonding", 0);
    let mut bytes = encode(&s);
    bytes.extend(field_varint(8, 7));
    let got = PumpState::from_proto(wire::PumpState::decode(bytes.as_slice()).unwrap()).unwrap();
    assert_eq!(got.slot, 7);
}

#[test]
fn pump_missing_non_optional_proto_fields_use_prost_defaults() {
    let got = PumpState::from_proto(wire::PumpState::default()).unwrap();
    assert!(got.programdata.is_empty());
    assert_eq!(got.deployed_slot, 0);
    assert!(!got.derived);
}

#[test]
fn pump_fixtures_are_real_pool_states_for_bonding_and_amm() {
    assert!(pool_sample("bonding", 0).pump.is_some());
    assert!(pool_sample("amm", 0).pump.is_some());
}

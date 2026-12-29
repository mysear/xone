mod wire_support;
// Field numbers and scalar kinds below are copied from state.proto lines 835-857.
use prost::Message;
use std::str::FromStr;
use wire_support::*;
use xone_domain::{
    trident::{BentoTokenState, ContractIdentity, TridentState},
    wire, Amount, Pool,
};

fn random_amount(rng: &mut SplitMix64, seed: u64) -> Amount {
    if seed == 0 {
        return Amount::zero();
    }
    let width = if seed == 199 {
        32
    } else {
        (rng.next() % 33) as usize
    };
    if seed == 199 {
        return Amount(num_bigint::BigUint::from_bytes_be(&vec![0xff; width]));
    }
    Amount(num_bigint::BigUint::from_bytes_be(&rng.bytes(width)))
}

fn identity(i: &ContractIdentity) -> Vec<u8> {
    let mut o = field_string(1, &i.address);
    o.extend(field_bytes(2, &hex_bytes(&i.code_sha256)));
    o
}
fn token(t: &BentoTokenState) -> Vec<u8> {
    let mut o = field_bytes(1, &hex_bytes(&t.token_code_sha256));
    for (n, a) in [
        (2, &t.reserve_shares),
        (3, &t.balance_shares),
        (4, &t.elastic),
        (5, &t.base),
        (6, &t.liquid_balance),
        (7, &t.price_cumulative_last),
    ] {
        let m = field_bytes(1, &a.to_be_bytes().unwrap());
        o.extend(field_message(n, &m));
    }
    if let Some(i) = &t.implementation {
        o.extend(field_message(8, &identity(i)));
    }
    o
}
fn encode(s: &TridentState) -> Vec<u8> {
    let mut o = field_bytes(1, &hex_bytes(&s.pool_code_sha256));
    o.extend(field_message(2, &identity(&s.factory)));
    o.extend(field_message(3, &identity(&s.master_deployer)));
    o.extend(field_message(4, &identity(&s.bento_box)));
    for t in &s.tokens {
        o.extend(field_message(5, &token(t)));
    }
    o.extend(field_varint(6, s.fee as u64));
    o.extend(field_varint(7, s.twap as u64));
    o.extend(field_varint(8, s.block_timestamp_last as u64));
    o.extend(field_bytes(
        9,
        &hex_bytes(s.block_hash.strip_prefix("0x").unwrap()),
    ));
    o.extend(field_varint(10, s.timestamp_ms));
    o
}
fn sample() -> TridentState {
    let v: serde_json::Value = serde_json::from_str(include_str!("../../../../integration/test/source/deployment-catalog/evidence/polygon-trident-pool-98426733.json")).unwrap();
    serde_json::from_value(v["pool"]["trident_constant_product"].clone()).unwrap()
}

#[test]
fn trident_proto_is_independently_field_numbered_in_both_directions() {
    let base = sample();
    for seed in 0..200u64 {
        let mut rng = SplitMix64::new(seed.wrapping_mul(0xd6e8_feb8_6659_fd93));
        let mut s = base.clone();
        s.pool_code_sha256 = rng.hex(32);
        s.factory.address = rng.text("factory");
        s.factory.code_sha256 = rng.hex(32);
        s.master_deployer.address = rng.text("master");
        s.master_deployer.code_sha256 = rng.hex(32);
        s.bento_box.address = rng.text("bento");
        s.bento_box.code_sha256 = rng.hex(32);
        s.fee = if seed == 0 { 0 } else { rng.next() as u32 };
        s.twap = seed != 0 && rng.next() & 1 == 1;
        s.block_timestamp_last = if seed == 199 {
            u32::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next() as u32
        };
        s.block_hash = format!("0x{}", rng.hex(32));
        s.timestamp_ms = if seed == 199 {
            u64::MAX
        } else if seed == 0 {
            0
        } else {
            rng.next()
        };
        for (i, token) in s.tokens.iter_mut().enumerate() {
            token.token_code_sha256 = rng.hex(32);
            for amount in [
                &mut token.reserve_shares,
                &mut token.balance_shares,
                &mut token.elastic,
                &mut token.base,
                &mut token.liquid_balance,
                &mut token.price_cumulative_last,
            ] {
                let amount_seed = if seed == 0 {
                    0
                } else if seed == 199 {
                    199
                } else {
                    seed + i as u64 + 1
                };
                *amount = random_amount(&mut rng, amount_seed);
            }
            token.implementation = if rng.next() & 1 == 0 {
                None
            } else {
                Some(ContractIdentity {
                    address: rng.text("impl"),
                    code_sha256: rng.hex(32),
                })
            };
        }
        if seed == 199 {
            s.tokens[0].price_cumulative_last = Amount::from_str(
                "115792089237316195423570985008687907853269984665640564039457584007913129639935",
            )
            .unwrap();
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
        assert_eq!(field(&fields, 5).len(), 2, "seed {seed}");
        let got = TridentState::from_proto(
            wire::TridentConstantProductState::decode(independent.as_slice()).unwrap(),
        )
        .unwrap();
        assert_eq!(got, s, "seed {seed}");
    }
}

#[test]
fn trident_rejects_missing_required_wire_fields_and_bad_amount_width() {
    let s = sample();
    let mut missing = wire::TridentConstantProductState::decode(encode(&s).as_slice()).unwrap();
    missing.fee = None;
    assert_eq!(
        TridentState::from_proto(missing).unwrap_err().0,
        "TRIDENT_WIRE_FIELDS"
    );
    let mut bad = wire::TridentConstantProductState::decode(encode(&s).as_slice()).unwrap();
    bad.tokens[0]
        .reserve_shares
        .as_mut()
        .unwrap()
        .uint256_be
        .pop();
    assert_eq!(
        TridentState::from_proto(bad).unwrap_err().0,
        "UINT256_REQUIRES_32_BE_BYTES"
    );
}

#[test]
fn trident_duplicate_scalar_uses_prost_last_value_behavior() {
    let s = sample();
    let mut bytes = encode(&s);
    bytes.extend(field_varint(6, 123));
    let got = TridentState::from_proto(
        wire::TridentConstantProductState::decode(bytes.as_slice()).unwrap(),
    )
    .unwrap();
    assert_eq!(got.fee, 123);
}

#[test]
fn trident_fixture_is_a_real_parser_observation() {
    let v: serde_json::Value = serde_json::from_str(include_str!("../../../../integration/test/source/deployment-catalog/evidence/polygon-trident-pool-98426733.json")).unwrap();
    let _: Pool = serde_json::from_value(v["pool"].clone()).unwrap();
}

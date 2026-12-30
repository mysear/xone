#[path = "support/account_corruption.rs"]
mod account_corruption;
#[path = "support/raydium_fixture.rs"]
mod raydium_fixture;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use raydium_fixture::Fixture;
use xone_solana_ingest::raydium::decode_raydium_cpmm;

fn wide_values(max: u64) -> Vec<i128> {
    let mut out: Vec<i128> = vec![0, 1, 2, 3, 7, 15, 31, 63, 127, 255, max]
        .into_iter()
        .map(i128::from)
        .collect();
    for shift in [8, 16, 24, 32, 48, 63] {
        let n = 1u64 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..192 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state % max.saturating_add(1)));
    }
    out.retain(|value| *value <= i128::from(max));
    out.sort_unstable();
    out.dedup();
    out
}

fn reader(f: &Fixture) -> Reader<'_> {
    Reader {
        name: "raydium-cpmm",
        accounts: f.accounts.clone(),
        decode: Box::new(|a: &Accounts| decode_raydium_cpmm(&f.chain, &f.pool, a, 100)),
        // These ranges are reserved/padding or deployment metadata that the
        // CPMM decoder intentionally does not use for quotes. Each range is a
        // single layout field group, rather than an entire account.
        unread: vec![
            Unread { account: f.pool.accounts[3].clone(), bytes: 9..12, reason: "AmmConfig bump/index alignment bytes are not used by quote state" },
            Unread { account: f.pool.accounts[3].clone(), bytes: 36..44, reason: "AmmConfig reserved alignment before authority keys is not read" },
            Unread { account: f.pool.accounts[3].clone(), bytes: 44..76, reason: "AmmConfig authority key is not used after configured identity validation" },
            Unread { account: f.pool.accounts[3].clone(), bytes: 76..108, reason: "AmmConfig creator authority key is not used by the quote decoder" },
            Unread { account: f.pool.id.clone(), bytes: 333..340, reason: "PoolState fee-ledger padding between known fee fields is not used for quotes" },
            Unread { account: f.pool.id.clone(), bytes: 42..43, reason: "PoolState reserved alignment byte before vault addresses is not read" },
            Unread { account: f.pool.id.clone(), bytes: 45..70, reason: "PoolState reserved bytes between discriminator and vault identity are not read" },
            Unread { account: f.pool.accounts[1].clone(), bytes: 76..108, reason: "SPL vault delegate pubkey payload is ignored because the delegate COption tag at byte 72 is None" },
            Unread { account: f.pool.accounts[2].clone(), bytes: 76..108, reason: "SPL vault delegate pubkey payload is ignored because the delegate COption tag at byte 72 is None" },
            Unread { account: f.pool.accounts[1].clone(), bytes: 113..121, reason: "SPL vault is_native payload is ignored because the non-native tag at byte 109 is None" },
            Unread { account: f.pool.accounts[2].clone(), bytes: 113..121, reason: "SPL vault is_native payload is ignored because the non-native tag at byte 109 is None" },
            Unread { account: f.pool.accounts[1].clone(), bytes: 133..165, reason: "SPL vault close-authority pubkey payload is ignored because the COption tag at byte 129 is None" },
            Unread { account: f.pool.accounts[2].clone(), bytes: 133..165, reason: "SPL vault close-authority pubkey payload is ignored because the COption tag at byte 129 is None" },
            Unread { account: f.pool.accounts[4].clone(), bytes: 0..4, reason: "SPL mint authority COption tag is bounded but its presence does not affect the CPMM quote" },
            Unread { account: f.pool.accounts[5].clone(), bytes: 0..4, reason: "SPL mint authority COption tag is bounded but its presence does not affect the CPMM quote" },
            Unread { account: f.pool.accounts[4].clone(), bytes: 4..36, reason: "SPL mint authority pubkey payload is ignored when the fixture authority tag is None" },
            Unread { account: f.pool.accounts[5].clone(), bytes: 4..36, reason: "SPL mint authority pubkey payload is ignored when the fixture authority tag is None" },
            Unread { account: f.pool.accounts[4].clone(), bytes: 36..44, reason: "SPL mint supply is not read by raydium.rs and is not used by the quote" },
            Unread { account: f.pool.accounts[5].clone(), bytes: 36..44, reason: "SPL mint supply is not read by raydium.rs and is not used by the quote" },
            Unread { account: f.pool.accounts[4].clone(), bytes: 46..50, reason: "SPL mint freeze-authority COption tag is bounded but does not affect the CPMM quote" },
            Unread { account: f.pool.accounts[5].clone(), bytes: 46..50, reason: "SPL mint freeze-authority COption tag is bounded but does not affect the CPMM quote" },
            Unread { account: f.pool.accounts[4].clone(), bytes: 50..82, reason: "SPL mint freeze-authority payload is ignored because the fixture freeze tag is None" },
            Unread { account: f.pool.accounts[5].clone(), bytes: 50..82, reason: "SPL mint freeze-authority payload is ignored because the fixture freeze tag is None" },
            Unread { account: raydium_fixture::PROGRAMDATA.into(), bytes: 12..13, reason: "Upgradeable-loader authority option byte is only bounded to zero or one and is not quote state" },
            Unread { account: raydium_fixture::PROGRAMDATA.into(), bytes: 13..45, reason: "Upgradeable-loader authority pubkey payload is deployment metadata, not quote state" },
            Unread { account: raydium_fixture::CLOCK.into(), bytes: 8..16, reason: "Clock epoch-start timestamp is not used by CPMM quote fields" },
            Unread { account: raydium_fixture::CLOCK.into(), bytes: 24..32, reason: "Clock leader-schedule epoch is not used by CPMM quote fields" },
        ],
        optional: vec![],
        fields: vec![
            Field { name: "protocol_fees0", account: f.pool.id.clone(), offset: 341, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().protocol_fees0.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "protocol_fees1", account: f.pool.id.clone(), offset: 349, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().protocol_fees1.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "fund_fees0", account: f.pool.id.clone(), offset: 357, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().fund_fees0.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "fund_fees1", account: f.pool.id.clone(), offset: 365, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().fund_fees1.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "creator_fees0", account: f.pool.id.clone(), offset: 397, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().creator_fees0.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "creator_fees1", account: f.pool.id.clone(), offset: 405, width: 8, signed: false, pool: |p| p.raydium_cpmm.as_ref().unwrap().creator_fees1.to_string(), values: wide_values(10_000), sync: account_corruption::no_sync, min_accepted: 100 },
        ],
        byte_limit: 400,
    }
}

#[test]
fn raydium_cpmm_reader() {
    let f = Fixture::new();
    let report = check(&reader(&f)).unwrap();
    println!("reader=raydium-cpmm {report:?}");
}

#[test]
fn raydium_cpmm_fee_above_protocol_limit_is_rejected() {
    let f = Fixture::new();
    let mut accounts = f.accounts.clone();
    accounts
        .get_mut(&f.pool.accounts[3])
        .unwrap()
        .data[12..20]
        .copy_from_slice(&1_000_001u64.to_le_bytes());
    let error = decode_raydium_cpmm(&f.chain, &f.pool, &accounts, 100).unwrap_err();
    assert_eq!(error.0, "RAYDIUM_FEE_RANGE");
}

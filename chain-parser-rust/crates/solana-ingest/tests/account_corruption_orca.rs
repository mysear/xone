#[path = "support/account_corruption.rs"]
mod account_corruption;
#[path = "orca_support.rs"]
mod orca_support;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use orca_support::Fixture;
use xone_solana_ingest::orca::decode_orca_whirlpool;

fn bounded_values(max: u64) -> Vec<i128> {
    let mut values: Vec<i128> = vec![0, 1, 2, 3, 7, 15, 31, 63, 127, 255, max]
        .into_iter()
        .map(i128::from)
        .collect();
    for shift in [8, 16, 24, 32, 48, 63] {
        let n = 1u64 << shift;
        values.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..192 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        values.push(i128::from(state % max.saturating_add(1)));
    }
    values.sort_unstable();
    values.dedup();
    values
}

fn wide_values() -> Vec<i128> {
    let base = 1i128 << 64;
    let mut values = vec![base - 128, base - 1, base, base + 1, base + 2, base + 127];
    values.extend((0..140).map(|n| base + n));
    values
}

fn reader(f: &Fixture) -> Reader<'_> {
    let pool = f.pool.id.clone();
    let vault0 = f.pool.accounts[1].clone();
    let vault1 = f.pool.accounts[2].clone();
    let clock = orca_support::CLOCK.to_owned();

    Reader {
        name: "orca-whirlpool-static",
        accounts: f.accounts.clone(),
        decode: Box::new(|a: &Accounts| decode_orca_whirlpool(&f.chain, &f.pool, a, 100)),
        unread: vec![
            Unread {
                account: f.pool.accounts[3].clone(),
                bytes: 8..40,
                reason: "WhirlpoolsConfig fee-authority pubkey is not used by swap arithmetic after discriminator and flags are checked",
            },
            Unread {
                account: f.pool.accounts[3].clone(),
                bytes: 40..72,
                reason: "WhirlpoolsConfig protocol-fee authority pubkey is not used by swap arithmetic",
            },
            Unread {
                account: f.pool.accounts[3].clone(),
                bytes: 72..104,
                reason: "WhirlpoolsConfig reward-emissions authority pubkey is not used by swap arithmetic",
            },
            Unread {
                account: f.pool.accounts[3].clone(),
                bytes: 104..106,
                reason: "WhirlpoolsConfig default fee tier is only range-checked and is not copied into the admitted pool state",
            },
            Unread {
                account: f.pool.accounts[3].clone(),
                bytes: 106..108,
                reason: "WhirlpoolsConfig feature flag bit is admission metadata and does not change quote arithmetic",
            },
            Unread {
                account: vault0.clone(),
                bytes: 76..108,
                reason: "SPL vault delegate pubkey payload is ignored when the delegate COption tag is None",
            },
            Unread {
                account: vault1.clone(),
                bytes: 76..108,
                reason: "SPL vault delegate pubkey payload is ignored when the delegate COption tag is None",
            },
            Unread {
                account: vault0,
                bytes: 133..165,
                reason: "SPL vault close-authority payload is ignored when the close-authority COption tag is None",
            },
            Unread {
                account: vault1,
                bytes: 133..165,
                reason: "SPL vault close-authority payload is ignored when the close-authority COption tag is None",
            },
            Unread {
                account: f.pool.accounts[1].clone(),
                bytes: 113..121,
                reason: "SPL native-rent reserve bytes are ignored for this non-native vault after the native tag is zero",
            },
            Unread {
                account: f.pool.accounts[2].clone(),
                bytes: 113..121,
                reason: "SPL native-rent reserve bytes are ignored for this non-native vault after the native tag is zero",
            },
            Unread {
                account: f.pool.accounts[4].clone(),
                bytes: 0..4,
                reason: "SPL mint authority COption tag is admitted as None or Some with a stale payload and is not used by quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[5].clone(),
                bytes: 0..4,
                reason: "SPL mint authority COption tag is admitted as None or Some with a stale payload and is not used by quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[4].clone(),
                bytes: 4..36,
                reason: "SPL mint authority pubkey payload is ignored when the authority COption is None",
            },
            Unread {
                account: f.pool.accounts[5].clone(),
                bytes: 4..36,
                reason: "SPL mint authority pubkey payload is ignored when the authority COption is None",
            },
            Unread {
                account: f.pool.accounts[4].clone(),
                bytes: 36..44,
                reason: "SPL mint supply is not copied into the static Whirlpool state and is not used by quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[5].clone(),
                bytes: 36..44,
                reason: "SPL mint supply is not copied into the static Whirlpool state and is not used by quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[4].clone(),
                bytes: 46..50,
                reason: "SPL mint freeze-authority COption tag is admission metadata and does not change quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[5].clone(),
                bytes: 46..50,
                reason: "SPL mint freeze-authority COption tag is admission metadata and does not change quote arithmetic",
            },
            Unread {
                account: f.pool.accounts[4].clone(),
                bytes: 50..82,
                reason: "SPL mint freeze-authority payload is ignored when its COption tag is None and does not affect decimals or transfer policy",
            },
            Unread {
                account: f.pool.accounts[5].clone(),
                bytes: 50..82,
                reason: "SPL mint freeze-authority payload is ignored when its COption tag is None and does not affect decimals or transfer policy",
            },
            Unread {
                account: orca_support::PD.to_owned(),
                bytes: 12..45,
                reason: "Upgradeable-loader authority and reserved metadata are deployment metadata; code bytes at 45 onward remain digest-checked",
            },
            Unread {
                account: clock.clone(),
                bytes: 8..16,
                reason: "Clock padding between slot and epoch is not part of the bank context",
            },
            Unread {
                account: clock,
                bytes: 24..32,
                reason: "Clock padding between epoch and timestamp is not part of the bank context",
            },
            Unread {
                account: f.pool.id.clone(),
                bytes: 333..365,
                reason: "Whirlpool reward authority and vault identity bytes are reserved for an unconfigured reward slot and do not affect this static quote",
            },
        ],
        optional: vec![],
        fields: vec![
            Field {
                name: "raw_vault0",
                account: f.pool.accounts[1].clone(),
                offset: 64,
                width: 8,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().raw_vault0.to_string(),
                values: bounded_values(u64::MAX),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "raw_vault1",
                account: f.pool.accounts[2].clone(),
                offset: 64,
                width: 8,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().raw_vault1.to_string(),
                values: bounded_values(u64::MAX),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "fee_rate",
                account: pool.clone(),
                offset: 45,
                width: 2,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().fee_rate.to_string(),
                values: bounded_values(60000),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "protocol_fee_rate",
                account: pool.clone(),
                offset: 47,
                width: 2,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().protocol_fee_rate.to_string(),
                values: bounded_values(2500),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "liquidity",
                account: pool.clone(),
                offset: 49,
                width: 16,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().liquidity.to_string(),
                values: wide_values(),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "sqrt_price_x64",
                account: pool.clone(),
                offset: 65,
                width: 16,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().sqrt_price_x64.to_string(),
                values: wide_values(),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "protocol_fee_owed0",
                account: pool.clone(),
                offset: 85,
                width: 8,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().protocol_fee_owed0.to_string(),
                values: bounded_values(u64::MAX),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "protocol_fee_owed1",
                account: pool.clone(),
                offset: 93,
                width: 8,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().protocol_fee_owed1.to_string(),
                values: bounded_values(u64::MAX),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "fee_growth_global0",
                account: pool.clone(),
                offset: 165,
                width: 16,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().fee_growth_global0.to_string(),
                values: wide_values(),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "fee_growth_global1",
                account: pool,
                offset: 245,
                width: 16,
                signed: false,
                pool: |p| p.orca_whirlpool.as_ref().unwrap().fee_growth_global1.to_string(),
                values: wide_values(),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
        ],
        byte_limit: 400,
    }
}

#[test]
fn orca_whirlpool_reader() {
    let f = Fixture::new(false);
    let report = check(&reader(&f)).unwrap();
    println!("reader=orca-whirlpool-static {report:?}");
}

#[test]
fn orca_adaptive_layout_baseline_decodes_without_corruption_reader() {
    let f = Fixture::new(true);
    assert!(decode_orca_whirlpool(&f.chain, &f.pool, &f.accounts, 100).is_ok());
}

#[test]
fn orca_state_owner_is_rejected() {
    let f = Fixture::new(false);
    let mut accounts = f.accounts.clone();
    accounts.get_mut(&f.pool.id).unwrap().owner = "Stake11111111111111111111111111111111111111".into();
    let error = decode_orca_whirlpool(&f.chain, &f.pool, &accounts, 100).unwrap_err();
    assert_eq!(error.0, "ACCOUNT_OWNER_OR_LAYOUT");
}

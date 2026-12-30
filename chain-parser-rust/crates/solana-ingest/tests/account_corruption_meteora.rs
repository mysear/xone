#[path = "support/account_corruption.rs"]
mod account_corruption;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use serde_json::{json, Value};
use xone_config::{Chain, PoolConfig};
use xone_solana_ingest::{meteora, raydium::RpcAccount};

fn fixture_case(index: usize) -> (Chain, PoolConfig, Accounts, u64) {
    let raw: Value = serde_json::from_str(include_str!("../../../test/contracts/meteora-mm.json")).unwrap();
    let decoder = &raw["decoder"];
    let pool: PoolConfig = serde_json::from_value(decoder["config"].clone()).unwrap();
    let chain: Chain = serde_json::from_value(json!({
        "key": "solana:mainnet-beta",
        "owner_service": "extreme",
        "assignment_version": 1,
        "genesis_hash": "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
        "rpc_urls": [],
        "confirmation_tag": "finalized",
        "auto_reorg_window": 64,
        "pools": [pool]
    }))
    .unwrap();
    let mut accounts = Accounts::new();
    for object in [&decoder["shared_accounts"], &decoder["cases"][index]["accounts"]] {
        for (id, value) in object.as_object().unwrap() {
            accounts.insert(id.clone(), RpcAccount::decode(value).unwrap());
        }
    }
    let slot = decoder["cases"][index]["pool"]["meteora"]["slot"]
        .as_u64()
        .unwrap_or(300000000);
    (chain, pool, accounts, slot)
}

fn pair_bytes(pool: &xone_domain::Pool) -> Vec<u8> {
    let hex = &pool.meteora.as_ref().unwrap().pair_data;
    hex::decode(hex).unwrap()
}

fn pair_u16(pool: &xone_domain::Pool, offset: usize) -> String {
    u16::from_le_bytes(pair_bytes(pool)[offset..offset + 2].try_into().unwrap()).to_string()
}

fn pair_u32(pool: &xone_domain::Pool, offset: usize) -> String {
    u32::from_le_bytes(pair_bytes(pool)[offset..offset + 4].try_into().unwrap()).to_string()
}

fn pair_i32(pool: &xone_domain::Pool, offset: usize) -> String {
    i32::from_le_bytes(pair_bytes(pool)[offset..offset + 4].try_into().unwrap()).to_string()
}

fn bounded_values(max: u64, original: u64) -> Vec<i128> {
    let mut out = vec![0, 1, 2, 3, 7, 15, 31, 63, 127, 255];
    for shift in [8, 16, 24, 32, 48] {
        let n = 1u64 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    out.extend(
        [max, original, original.saturating_sub(1), original.saturating_add(1)]
            .map(i128::from),
    );
    let mut state = original.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for _ in 0..256 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state % max.saturating_add(1)));
    }
    out.retain(|value| *value <= i128::from(max));
    out.sort_unstable();
    out.dedup();
    out
}

fn values(original: u64) -> Vec<i128> {
    bounded_values(i64::MAX as u64, original)
}

fn active_values(low: i32, high: i32) -> Vec<i128> {
    let mut out = vec![low as i128, high as i128, -1, 0, 1];
    let span = (high as i64 - low as i64 + 1) as u64;
    let mut state = 0x243f_6a88_85a3_08d3u64;
    for _ in 0..256 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(low as i128 + i128::from(state % span));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn sync_native_vault(accounts: &mut Accounts, value: i128) {
    let mint = bs58::decode("So11111111111111111111111111111111111111112")
        .into_vec()
        .unwrap();
    let id = accounts
        .iter()
        .find(|(_, account)| account.data.len() == 165 && account.data[..32] == mint[..])
        .map(|(id, _)| id.clone())
        .unwrap();
    let account = accounts.get_mut(&id).unwrap();
    let rent_backing = account.lamports.saturating_sub(
        u64::from_le_bytes(account.data[113..121].try_into().unwrap()),
    );
    account.lamports = rent_backing.saturating_add(value as u64);
}

fn reader<'a>(
    chain: &'a Chain,
    pool: &'a PoolConfig,
    accounts: Accounts,
    slot: u64,
) -> Reader<'a> {
    let pair = pool.id.clone();
    let vault0 = pool.accounts[1].clone();
    let vault1 = pool.accounts[2].clone();
    let clock = xone_solana_ingest::raydium::CLOCK.to_owned();
    let mint0 = pool.accounts[3].clone();
    let mint1 = pool.accounts[4].clone();
    let reserve0 = u64::from_le_bytes(accounts[&vault0].data[64..72].try_into().unwrap());
    let reserve1 = u64::from_le_bytes(accounts[&vault1].data[64..72].try_into().unwrap());
    Reader {
        name: "meteora-dlmm",
        accounts,
        decode: Box::new(move |a: &Accounts| meteora::decode(chain, pool, a, slot)),
        unread: vec![
            Unread {
                account: clock.clone(),
                bytes: 8..16,
                reason: "Clock epoch-start timestamp bytes are not read by the classic Meteora decoder and cannot affect the quote",
            },
            Unread {
                account: clock.clone(),
                bytes: 16..24,
                reason: "Clock epoch bytes are retained only for Token-2022 bank metadata and do not affect the classic Meteora quote",
            },
            Unread {
                account: clock,
                bytes: 24..32,
                reason: "Clock leader-schedule epoch bytes are not read by Meteora and cannot affect the quote",
            },
            Unread {
                account: vault0.clone(),
                bytes: 76..108,
                reason: "SPL vault delegate pubkey payload is ignored because the fixture delegate COption tag at 72 is None",
            },
            Unread {
                account: vault1.clone(),
                bytes: 76..108,
                reason: "SPL vault delegate pubkey payload is ignored because the fixture delegate COption tag at 72 is None",
            },
            Unread {
                account: vault0,
                bytes: 113..121,
                reason: "SPL is_native payload only changes the backing floor, which remains above the unchanged reserve in this fixture",
            },
            Unread {
                account: vault1.clone(),
                bytes: 113..121,
                reason: "SPL is_native payload is not used for this non-native vault because its tag at 109 is None",
            },
            Unread {
                account: pool.accounts[1].clone(),
                bytes: 133..165,
                reason: "SPL vault close-authority payload is ignored because the close-authority COption tag at 129 is None",
            },
            Unread {
                account: pool.accounts[2].clone(),
                bytes: 133..165,
                reason: "SPL vault close-authority payload is ignored because the close-authority COption tag at 129 is None",
            },
            Unread {
                account: mint0.clone(),
                bytes: 0..4,
                reason: "SPL mint authority COption tag is bounded but does not affect the Meteora quote",
            },
            Unread {
                account: mint1.clone(),
                bytes: 0..4,
                reason: "SPL mint authority COption tag is bounded but does not affect the Meteora quote",
            },
            Unread {
                account: mint0.clone(),
                bytes: 4..36,
                reason: "SPL mint authority pubkey payload is ignored because the fixture authority tag is None",
            },
            Unread {
                account: mint1.clone(),
                bytes: 4..36,
                reason: "SPL mint authority pubkey payload is ignored because the fixture authority tag is None",
            },
            Unread {
                account: mint0.clone(),
                bytes: 36..44,
                reason: "SPL mint supply is not read by meteora.rs and is not used by the quote",
            },
            Unread {
                account: mint1.clone(),
                bytes: 36..44,
                reason: "SPL mint supply is not read by meteora.rs and is not used by the quote",
            },
            Unread {
        account: mint0.clone(),
                bytes: 44..45,
                reason: "SPL mint decimals are not validated by meteora.rs:141-143 and are not used in the quote",
            },
            Unread {
                account: mint0.clone(),
                bytes: 46..47,
                reason: "SPL freeze-authority COption tag byte is only bounded to zero or one at meteora.rs:143 and is not used in the quote",
            },
            Unread {
                account: mint1.clone(),
                bytes: 46..47,
                reason: "SPL freeze-authority COption tag byte is only bounded to zero or one at meteora.rs:143 and is not used in the quote",
            },
            Unread {
                account: mint0,
                bytes: 50..82,
                reason: "SPL mint freeze-authority payload is ignored because the freeze COption tag at 46 is None",
            },
            Unread {
                account: mint1,
                bytes: 50..82,
                reason: "SPL mint freeze-authority payload is ignored because the freeze COption tag at 46 is None",
            },
        ],
        optional: vec![],
        fields: vec![
            Field {
                name: "raw_vault0_reserve",
                account: pool.accounts[1].clone(),
                offset: 64,
                width: 8,
                signed: false,
                pool: |p| p.reserve0.0.to_string(),
                values: values(reserve0),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "raw_vault1_reserve",
                account: pool.accounts[2].clone(),
                offset: 64,
                width: 8,
                signed: false,
                pool: |p| p.reserve1.0.to_string(),
                values: values(reserve1),
                sync: sync_native_vault,
                min_accepted: 100,
            },
            Field {
                name: "timestamp",
                account: xone_solana_ingest::raydium::CLOCK.to_owned(),
                offset: 32,
                width: 8,
                signed: false,
                pool: |p| p.meteora.as_ref().unwrap().timestamp.to_string(),
                values: values(slot),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "pair_active_id",
                account: pair.clone(),
                offset: 76,
                width: 4,
                signed: true,
                pool: |p| pair_i32(p, 76),
                values: active_values(-1768, 1768),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "pair_base_factor",
                account: pair.clone(),
                offset: 14,
                width: 2,
                signed: false,
                pool: |p| pair_u16(p, 14),
                values: bounded_values(10000, 5000),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "pair_variable_fee_control",
                account: pair.clone(),
                offset: 20,
                width: 4,
                signed: false,
                pool: |p| pair_u32(p, 20),
                values: bounded_values(10_000_000, 150_000),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
            Field {
                name: "pair_protocol_share",
                account: pair,
                offset: 32,
                width: 2,
                signed: false,
                pool: |p| pair_u16(p, 32),
                values: bounded_values(2500, 0),
                sync: account_corruption::no_sync,
                min_accepted: 100,
            },
        ],
        byte_limit: 200,
    }
}

#[test]
fn meteora_dlmm_reader() {
    let (chain, pool, accounts, slot) = fixture_case(0);
    let report = check(&reader(&chain, &pool, accounts, slot)).unwrap();
    println!("reader=meteora-dlmm {report:?}");
}

#[test]
fn meteora_recorded_mm_orders_bitmap_token2022_and_rewards_baselines_decode() {
    let raw: Value = serde_json::from_str(include_str!("../../../test/contracts/meteora-mm.json")).unwrap();
    let count = raw["decoder"]["cases"].as_array().unwrap().len();
    let mut decoded = 0;
    for index in 0..count {
        let (chain, pool, accounts, slot) = fixture_case(index);
        if meteora::decode(&chain, &pool, &accounts, slot).is_ok() {
            decoded += 1;
        }
    }
    assert!(decoded >= 50, "decoded recorded Meteora cases={decoded}");
}

#[test]
fn meteora_pair_discriminator_is_rejected() {
    let (chain, pool, mut accounts, slot) = fixture_case(0);
    accounts.get_mut(&pool.id).unwrap().data[..8].fill(0);
    let error = meteora::decode(&chain, &pool, &accounts, slot).unwrap_err();
    assert_eq!(error.0, "METEORA_DEPENDENCY_IDENTITY");
}

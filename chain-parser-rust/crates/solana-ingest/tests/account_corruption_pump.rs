#[path = "support/account_corruption.rs"]
mod account_corruption;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use serde_json::{json, Value};
use xone_config::{Chain, PoolConfig};
use xone_domain::{pump as domain_pump, pump_amm, Pool};
use xone_solana_ingest::pump;
use xone_solana_ingest::raydium::RpcAccount;

fn fixture(path: &str, index: usize) -> (Chain, PoolConfig, Accounts, u64) {
    let raw: Value = if path == "amm" {
        serde_json::from_str(include_str!("../../../test/contracts/pump-amm-decoder.json")).unwrap()
    } else {
        serde_json::from_str(include_str!("../../../test/contracts/pump-bonding-decoder.json")).unwrap()
    };
    let pool: PoolConfig = serde_json::from_value(raw["config"].clone()).unwrap();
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
    for object in [&raw["shared_accounts"], &raw["cases"][index]["accounts"]] {
        for (id, value) in object.as_object().unwrap() {
            accounts.insert(id.clone(), pump::decode_account(value).unwrap());
        }
    }
    let slot = raw["cases"][index]["pool"]["pump"]["slot"]
        .as_u64()
        .unwrap();
    (chain, pool, accounts, slot)
}

fn values(original: u64) -> Vec<i128> {
    let mut out = vec![0, 1, 2, 3, 7, 15, 31, 63, 127, 255];
    for shift in [8, 16, 24, 32, 40, 48, 56] {
        let n = 1u64 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    out.extend([u64::MAX - 1, u64::MAX].map(i128::from));
    // Keep the candidate set bounded while covering the full u64 domain.  The
    // multiplicative sequence is deterministic and spans small values through
    // the high end, unlike a repeated 0..100 sweep.
    let mut state = original.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for _ in 0..64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state));
    }
    for delta in 1..=8 {
        out.push(i128::from(original.saturating_add(delta)));
    }
    out.push(i128::from(original));
    out.sort_unstable();
    out.dedup();
    out
}

fn bps_values() -> Vec<i128> {
    let mut out = vec![0, 1, 2, 3, 7, 15, 31, 63, 99, 100, 999, 1000, 2500, 5000, 7500, 9999, 10000];
    let mut state = 0x517c_c1b7_2722_0a95u64;
    for _ in 0..88 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state % 10_001));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn bonding_values(original: u64) -> Vec<i128> {
    let mut out = values(original);
    for delta in 9..=128 {
        out.push(i128::from(original.saturating_add(delta)));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn timestamp_values(original: u64) -> Vec<i128> {
    let max = i64::MAX as u64;
    let mut out: Vec<i128> = vec![
        0,
        1,
        2,
        3,
        7,
        15,
        31,
        63,
        127,
        255,
        i128::from(max - 1),
        i128::from(max),
    ];
    for shift in [8, 16, 24, 32, 40, 48, 56] {
        let n = 1u64 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    let mut state = original.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for _ in 0..64 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state % max));
    }
    for delta in 1..=8 {
        out.push(i128::from(original.saturating_add(delta)));
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn read_account_bytes(pool: &Pool, address: &str) -> Vec<u8> {
    let account = pool
        .pump
        .as_ref()
        .unwrap()
        .accounts
        .iter()
        .find(|account| account.address == address)
        .unwrap();
    hex::decode(&account.data).unwrap()
}

fn read_account_u64(pool: &Pool, address: &str, offset: usize) -> String {
    let data = read_account_bytes(pool, address);
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap()).to_string()
}

fn curve_u64(pool: &Pool, offset: usize) -> String {
    read_account_u64(pool, &pool.pool_id, offset)
}

fn virtual_token_reserves(pool: &Pool) -> String {
    curve_u64(pool, 8)
}

fn virtual_sol_reserves(pool: &Pool) -> String {
    curve_u64(pool, 16)
}

fn real_token_reserves(pool: &Pool) -> String {
    curve_u64(pool, 24)
}

fn real_sol_reserves(pool: &Pool) -> String {
    curve_u64(pool, 32)
}

fn pump_timestamp(pool: &Pool) -> String {
    pool.pump.as_ref().unwrap().timestamp.to_string()
}
fn amm_vault0(pool: &Pool) -> String {
    read_account_u64(pool, &pool.pump.as_ref().unwrap().vault, 64)
}
fn amm_vault1(pool: &Pool) -> String {
    let curve = read_account_bytes(pool, &pool.pool_id);
    let address = bs58::encode(&curve[171..203]).into_string();
    read_account_u64(pool, &address, 64)
}
fn fee_protocol(pool: &Pool) -> String {
    let id = domain_pump::PumpState::fee_id().unwrap();
    read_account_u64(pool, &id, 93)
}
fn fee_creator(pool: &Pool) -> String {
    let id = domain_pump::PumpState::fee_id().unwrap();
    read_account_u64(pool, &id, 101)
}

fn amm_fee_protocol(pool: &Pool) -> String {
    read_account_u64(pool, &pump_amm::fee_id().unwrap(), 93)
}

fn amm_fee_creator(pool: &Pool) -> String {
    read_account_u64(pool, &pump_amm::fee_id().unwrap(), 101)
}

fn state_account_u64(pool: &Pool, address: &str, offset: usize) -> String {
    let account = pool
        .pump
        .as_ref()
        .unwrap()
        .accounts
        .iter()
        .find(|account| account.address == address)
        .unwrap();
    let data = hex::decode(&account.data).unwrap();
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap()).to_string()
}

fn amm_global_fee_limit(pool: &Pool) -> String {
    state_account_u64(pool, &pump_amm::global_id().unwrap(), 899)
}

fn write_u64(account: &mut RpcAccount, offset: usize, value: u64) {
    account.data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn find_curve(accounts: &Accounts) -> String {
    accounts
        .iter()
        .find(|(_, account)| account.owner == domain_pump::PROGRAM && account.data.len() == 166)
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn find_global(accounts: &Accounts) -> String {
    accounts
        .iter()
        .find(|(_, account)| account.owner == domain_pump::PROGRAM && account.data.len() == 1088)
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn find_mint(accounts: &Accounts) -> String {
    accounts
        .iter()
        .find(|(_, account)| {
            account.owner == domain_pump::TOKEN && account.data.len() >= 82 && account.data[44] == 6
        })
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn find_vault(accounts: &Accounts, mint: &str) -> String {
    let mint_bytes = bs58::decode(mint).into_vec().unwrap();
    accounts
        .iter()
        .find(|(_, account)| {
            account.owner == domain_pump::TOKEN
                && account.data.len() >= 72
                && account.data[..32] == mint_bytes[..]
        })
        .map(|(id, _)| id.clone())
        .unwrap()
}

fn sync_virtual_token(accounts: &mut Accounts, value: i128) {
    let curve = find_curve(accounts);
    let global = find_global(accounts);
    let d24 = u64::from_le_bytes(accounts[&curve].data[24..32].try_into().unwrap());
    let g89 = u64::from_le_bytes(accounts[&global].data[89..97].try_into().unwrap());
    let new = value as u64;
    write_u64(accounts.get_mut(&curve).unwrap(), 8, new);
    write_u64(accounts.get_mut(&global).unwrap(), 73, new.saturating_sub(d24).saturating_add(g89));
}

fn sync_virtual_sol(accounts: &mut Accounts, value: i128) {
    let curve = find_curve(accounts);
    let global = find_global(accounts);
    let d32 = u64::from_le_bytes(accounts[&curve].data[32..40].try_into().unwrap());
    let new = value as u64;
    let global_value = new.saturating_sub(d32);
    write_u64(accounts.get_mut(&curve).unwrap(), 16, new);
    write_u64(accounts.get_mut(&curve).unwrap(), 142, global_value);
    write_u64(accounts.get_mut(&global).unwrap(), 81, global_value);
}

fn sync_real_token(accounts: &mut Accounts, value: i128) {
    let curve = find_curve(accounts);
    let global = find_global(accounts);
    let mint = find_mint(accounts);
    let vault = find_vault(accounts, &mint);
    let d8 = u64::from_le_bytes(accounts[&curve].data[8..16].try_into().unwrap());
    let g73 = u64::from_le_bytes(accounts[&global].data[73..81].try_into().unwrap());
    let g89 = u64::from_le_bytes(accounts[&global].data[89..97].try_into().unwrap());
    let new = value as u64;
    write_u64(accounts.get_mut(&curve).unwrap(), 24, new);
    write_u64(accounts.get_mut(&curve).unwrap(), 8, new.saturating_add(g73.saturating_sub(g89)));
    accounts.get_mut(&curve).unwrap().data[48] = u8::from(new == 0);
    write_u64(accounts.get_mut(&vault).unwrap(), 64, new);
    let _ = d8;
}

fn sync_real_sol(accounts: &mut Accounts, value: i128) {
    let curve = find_curve(accounts);
    let global = find_global(accounts);
    let new = value as u64;
    let g81 = u64::from_le_bytes(accounts[&global].data[81..89].try_into().unwrap());
    write_u64(accounts.get_mut(&curve).unwrap(), 32, new);
    write_u64(accounts.get_mut(&curve).unwrap(), 16, new.saturating_add(g81));
    accounts.get_mut(&curve).unwrap().lamports = 2_046_240u64.saturating_add(new);
}

fn sync_amm_native_vault(accounts: &mut Accounts, value: i128) {
    let mint = bs58::decode("So11111111111111111111111111111111111111112")
        .into_vec()
        .unwrap();
    let pool_id = accounts
        .iter()
        .find(|(_, account)| {
            account.owner == pump_amm::PROGRAM && account.data.len() == 287
        })
        .map(|(id, _)| bs58::decode(id).into_vec().unwrap())
        .unwrap();
    let id = accounts
        .iter()
        .find(|(_, account)| {
            account.data.len() == 165
                && account.data[..32] == mint[..]
                && account.data[32..64] == pool_id[..]
        })
        .map(|(id, _)| id.clone())
        .unwrap();
    let account = accounts.get_mut(&id).unwrap();
    let native_reserve = u64::from_le_bytes(account.data[113..121].try_into().unwrap());
    account.lamports = native_reserve.saturating_add(value as u64);
}

fn reader<'a>(
    name: &'static str,
    chain: &'a Chain,
    pool: &'a PoolConfig,
    accounts: Accounts,
    slot: u64,
    amm: bool,
) -> Reader<'a> {
    let clock = xone_solana_ingest::raydium::CLOCK.to_owned();
    let curve = pool.id.clone();
    let baseline = pump::decode(chain, pool, &accounts, slot).unwrap();
    let curve_bytes = accounts[&curve].data.clone();
    let fee_id = if amm {
        pump_amm::fee_id().unwrap()
    } else {
        domain_pump::PumpState::fee_id().unwrap()
    };
    let unread = vec![
        Unread {
            account: clock.clone(),
            bytes: 8..16,
            reason: "Clock epoch is not exposed by Pump state and cannot change the quote",
        },
        Unread {
            account: clock,
            bytes: 16..32,
            reason: "Clock leader-schedule epoch and padding are not exposed by Pump state and cannot change the quote",
        },
    ];
    let mut fields = Vec::new();
    if amm {
        let vault0 = baseline.pump.as_ref().unwrap().vault.clone();
        let vault1 = bs58::encode(&curve_bytes[171..203]).into_string();
        let reserve0 = baseline.reserve0.0.to_u64_digits().first().copied().unwrap_or(0);
        let reserve1 = baseline.reserve1.0.to_u64_digits().first().copied().unwrap_or(0);
        fields.extend([
            Field { name: "amm_vault0_reserve", account: vault0, offset: 64, width: 8, signed: false, pool: amm_vault0, values: values(reserve0), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "amm_vault1_reserve", account: vault1, offset: 64, width: 8, signed: false, pool: amm_vault1, values: values(reserve1), sync: sync_amm_native_vault, min_accepted: 100 },
            Field { name: "amm_fee_protocol_bps", account: fee_id.clone(), offset: 93, width: 8, signed: false, pool: amm_fee_protocol, values: bps_values(), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "amm_fee_creator_bps", account: fee_id, offset: 101, width: 8, signed: false, pool: amm_fee_creator, values: bps_values(), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "amm_global_fee_limit", account: pump_amm::global_id().unwrap(), offset: 899, width: 8, signed: false, pool: amm_global_fee_limit, values: bps_values(), sync: account_corruption::no_sync, min_accepted: 100 },
        ]);
    } else {
        let d = &curve_bytes;
        let read = |offset: usize| u64::from_le_bytes(d[offset..offset + 8].try_into().unwrap());
        fields.extend([
            Field { name: "virtual_token_reserves", account: curve.clone(), offset: 8, width: 8, signed: false, pool: virtual_token_reserves, values: bonding_values(read(8)), sync: sync_virtual_token, min_accepted: 100 },
            Field { name: "virtual_sol_reserves", account: curve.clone(), offset: 16, width: 8, signed: false, pool: virtual_sol_reserves, values: bonding_values(read(16)), sync: sync_virtual_sol, min_accepted: 100 },
            Field { name: "real_token_reserves", account: curve.clone(), offset: 24, width: 8, signed: false, pool: real_token_reserves, values: bonding_values(read(24)), sync: sync_real_token, min_accepted: 100 },
            Field { name: "real_sol_reserves", account: curve.clone(), offset: 32, width: 8, signed: false, pool: real_sol_reserves, values: bonding_values(read(32)), sync: sync_real_sol, min_accepted: 100 },
            Field { name: "bonding_fee_protocol_bps", account: fee_id.clone(), offset: 93, width: 8, signed: false, pool: fee_protocol, values: bps_values(), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "bonding_fee_creator_bps", account: fee_id, offset: 101, width: 8, signed: false, pool: fee_creator, values: bps_values(), sync: account_corruption::no_sync, min_accepted: 100 },
        ]);
    }
    fields.push(Field {
        name: "timestamp",
        account: xone_solana_ingest::raydium::CLOCK.to_owned(),
        offset: 32,
        width: 8,
        signed: false,
        pool: pump_timestamp,
        values: timestamp_values(baseline.pump.as_ref().unwrap().timestamp),
        sync: account_corruption::no_sync,
        min_accepted: 100,
    });
    Reader {
        name,
        accounts,
        decode: Box::new(move |a: &Accounts| pump::decode(chain, pool, a, slot)),
        unread,
        optional: vec![],
        fields,
        byte_limit: 200,
    }
}

#[test]
fn pump_bonding_reader() {
    let (chain, pool, accounts, slot) = fixture("bonding", 0);
    let report = check(&reader("pump-bonding", &chain, &pool, accounts, slot, false)).unwrap();
    println!("reader=pump-bonding {report:?}");
}

#[test]
fn pump_amm_reader() {
    let (chain, pool, accounts, slot) = fixture("amm", 0);
    let report = check(&reader("pump-amm", &chain, &pool, accounts, slot, true)).unwrap();
    println!("reader=pump-amm {report:?}");
}

#[test]
fn pump_amm_vault_length_regression_is_fail_closed() {
    let (chain, pool, accounts, slot) = fixture("amm", 0);
    let raw = accounts[&pool.id].data.clone();
    let vault_ids = [
        bs58::encode(&raw[139..171]).into_string(),
        bs58::encode(&raw[171..203]).into_string(),
    ];
    for id in vault_ids {
        for length in [0usize, 164, 166] {
            let mut changed = accounts.clone();
            changed.get_mut(&id).unwrap().data.resize(length, 0);
            let error = pump::decode(&chain, &pool, &changed, slot).unwrap_err();
            assert_eq!(error.0, "PUMP_VAULT_LAYOUT", "vault={id} length={length}");
        }
    }
}

#[test]
fn pump_recorded_bonding_and_amm_cases_decode() {
    for (path, count) in [("bonding", 5usize), ("amm", 27usize)] {
        for index in 0..count {
            let (chain, pool, accounts, slot) = fixture(path, index);
            assert!(pump::decode(&chain, &pool, &accounts, slot).is_ok(), "{path} case {index}");
        }
    }
}

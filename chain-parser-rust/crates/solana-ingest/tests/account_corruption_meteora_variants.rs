#[path = "support/account_corruption.rs"]
mod account_corruption;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use serde_json::{json, Value};
use xone_config::{Chain, PoolConfig};
use xone_domain::Pool;
use xone_solana_ingest::{meteora, raydium::RpcAccount};

fn load(path: &str) -> (Chain, PoolConfig, Accounts, u64) {
    let raw: Value = serde_json::from_str(path).unwrap();
    let decoder = &raw["decoder"];
    let row = &decoder["cases"][0];
    let config = row.get("config").cloned().unwrap_or_else(|| decoder["config"].clone());
    let pool: PoolConfig = serde_json::from_value(config).unwrap();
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
    for object in [&decoder["shared_accounts"], &row["accounts"]] {
        for (id, value) in object.as_object().unwrap() {
            accounts.insert(id.clone(), RpcAccount::decode(value).unwrap());
        }
    }
    let slot = row["pool"]["meteora"]["slot"].as_u64().unwrap();
    (chain, pool, accounts, slot)
}

fn bytes(pool: &Pool) -> Vec<u8> {
    hex::decode(&pool.meteora.as_ref().unwrap().pair_data).unwrap()
}
fn pair_u16(pool: &Pool, offset: usize) -> String {
    u16::from_le_bytes(bytes(pool)[offset..offset + 2].try_into().unwrap()).to_string()
}
fn pair_u32(pool: &Pool, offset: usize) -> String {
    u32::from_le_bytes(bytes(pool)[offset..offset + 4].try_into().unwrap()).to_string()
}
fn pair_i32(pool: &Pool, offset: usize) -> String {
    i32::from_le_bytes(bytes(pool)[offset..offset + 4].try_into().unwrap()).to_string()
}
fn candidates(max: u64, original: u64) -> Vec<i128> {
    let mut out: Vec<i128> = [0, 1, 2, 3, 7, 15, 31, 63, 127, 255, max, original]
        .map(i128::from)
        .into();
    for shift in [8, 16, 24, 32, 48] {
        let n = 1u64 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)].map(i128::from));
    }
    let mut state = original.wrapping_add(0x9e37_79b9_7f4a_7c15);
    for _ in 0..180 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state % max.saturating_add(1)));
    }
    out.retain(|v| *v <= i128::from(max));
    out.sort_unstable();
    out.dedup();
    out
}
fn active_candidates() -> Vec<i128> {
    let mut out = Vec::new();
    for n in -1768..=1768 {
        if n % 17 == 0 { out.push(i128::from(n)); }
    }
    out.extend([-1768, -1, 0, 1, 1768].map(i128::from));
    out.sort_unstable();
    out.dedup();
    out
}
fn sync_native(accounts: &mut Accounts, value: i128) {
    let mint = bs58::decode("So11111111111111111111111111111111111111112").into_vec().unwrap();
    let id = accounts.iter().find(|(_, a)| {
        a.data.len() >= 165 && a.data[..32] == mint[..] && a.data[32..64] != [0; 32]
    }).map(|(id, _)| id.clone()).unwrap();
    let a = accounts.get_mut(&id).unwrap();
    let native = u64::from_le_bytes(a.data[113..121].try_into().unwrap());
    a.lamports = native.saturating_add(value as u64);
}
fn sync_bin_side(accounts: &mut Accounts, value: i128, side: usize) {
    let new = value as u64;
    let mut sum = 0u64;
    let mut target = None;
    for (id, account) in accounts.iter() {
        if account.data.len() != 10136 { continue; }
        for j in 0..70 {
            let o = 56 + j * 144 + side * 8;
            let amount = u64::from_le_bytes(account.data[o..o + 8].try_into().unwrap());
            sum = sum.saturating_add(amount);
            if target.is_none() && amount > 0 { target = Some((id.clone(), o)); }
        }
    }
    let (id, offset) = target.unwrap();
    let delta = new.saturating_sub(sum);
    let account = accounts.get_mut(&id).unwrap();
    let old = u64::from_le_bytes(account.data[offset..offset + 8].try_into().unwrap());
    account.data[offset..offset + 8].copy_from_slice(&old.saturating_add(delta).to_le_bytes());
}
fn sync_reserve0(accounts: &mut Accounts, value: i128) {
    sync_bin_side(accounts, value, 0);
}
fn sync_reserve1(accounts: &mut Accounts, value: i128) {
    sync_bin_side(accounts, value, 1);
    sync_native(accounts, value);
}
fn reserve_candidates(original: u64) -> Vec<i128> {
    let mut out = Vec::new();
    for n in 0..=220 { out.push(i128::from(original.saturating_add(n))); }
    out.extend([original.saturating_add(1 << 8), original.saturating_add(1 << 16), u64::MAX - 1, u64::MAX].map(i128::from));
    out.sort_unstable(); out.dedup(); out
}

fn reader<'a>(name: &'static str, chain: &'a Chain, pool: &'a PoolConfig,
    accounts: Accounts, slot: u64) -> Reader<'a> {
    let pair = pool.id.clone();
    let vault0 = pool.accounts[1].clone();
    let vault1 = pool.accounts[2].clone();
    let mint0 = pool.accounts[3].clone();
    let mint1 = pool.accounts[4].clone();
    let clock = xone_solana_ingest::raydium::CLOCK.to_owned();
    let r0 = u64::from_le_bytes(accounts[&vault0].data[64..72].try_into().unwrap());
    let r1 = u64::from_le_bytes(accounts[&vault1].data[64..72].try_into().unwrap());
    let timestamp = u64::from_le_bytes(accounts[&xone_solana_ingest::raydium::CLOCK.to_owned()].data[32..40].try_into().unwrap());
    let mut unread = vec![
        Unread { account: clock.clone(), bytes: 8..16, reason: "clock epoch-start timestamp is not quote state" },
        Unread { account: clock.clone(), bytes: 16..24, reason: "clock epoch metadata is not quote state for this variant" },
        Unread { account: clock, bytes: 24..32, reason: "clock leader-schedule epoch is not quote state" },
        Unread { account: vault0.clone(), bytes: 76..108, reason: "SPL delegate payload is ignored with a None delegate tag" },
        Unread { account: vault1.clone(), bytes: 76..108, reason: "SPL delegate payload is ignored with a None delegate tag" },
        Unread { account: vault0.clone(), bytes: 113..121, reason: "non-native is_native payload is not used by the quote" },
        Unread { account: vault1.clone(), bytes: 113..121, reason: "native backing payload only supplies the unchanged rent floor" },
        Unread { account: vault0.clone(), bytes: 133..165, reason: "close-authority payload is ignored with a None tag" },
        Unread { account: vault1.clone(), bytes: 133..165, reason: "close-authority payload is ignored with a None tag" },
    ];
    if pool.protocol == "meteora-dlmm-token2022" {
        unread.retain(|u| !(u.account == xone_solana_ingest::raydium::CLOCK && u.bytes.start == 16));
        unread.retain(|u| u.account != pool.accounts[1]);
    }
    for (mint_index, mint) in [mint0.clone(), mint1.clone()].into_iter().enumerate() {
        let len = accounts[&mint].data.len();
        if len == 82 {
            unread.push(Unread { account: mint.clone(), bytes: 0..4, reason: "authority COption tag is bounded but not quote state" });
            unread.push(Unread { account: mint.clone(), bytes: 4..36, reason: "authority payload is ignored with a None tag" });
            unread.push(Unread { account: mint.clone(), bytes: 36..44, reason: "mint supply is not used by the Meteora quote" });
            if mint_index == 0 {
                unread.push(Unread { account: mint.clone(), bytes: 44..45, reason: "mint decimals are not used by this quote path" });
            }
            unread.push(Unread { account: mint.clone(), bytes: 46..47, reason: "freeze COption tag is bounded but not quote state" });
            unread.push(Unread { account: mint, bytes: 50..82, reason: "freeze authority payload is ignored with a None tag" });
        }
    }
    let base = meteora::decode(chain, pool, &accounts, slot).unwrap();
    let mut fields = vec![
        Field { name: "reserve0", account: vault0, offset: 64, width: 8, signed: false, pool: |p| p.reserve0.0.to_string(), values: reserve_candidates(r0), sync: sync_reserve0, min_accepted: 100 },
        Field { name: "reserve1", account: vault1, offset: 64, width: 8, signed: false, pool: |p| p.reserve1.0.to_string(), values: reserve_candidates(r1), sync: sync_reserve1, min_accepted: 100 },
        Field { name: "timestamp", account: xone_solana_ingest::raydium::CLOCK.to_owned(), offset: 32, width: 8, signed: false, pool: |p| p.meteora.as_ref().unwrap().timestamp.to_string(), values: reserve_candidates(timestamp), sync: account_corruption::no_sync, min_accepted: 100 },
        Field { name: "active_id", account: pair.clone(), offset: 76, width: 4, signed: true, pool: |p| pair_i32(p, 76), values: active_candidates(), sync: account_corruption::no_sync, min_accepted: 100 },
        Field { name: "base_factor", account: pair.clone(), offset: 14, width: 2, signed: false, pool: |p| pair_u16(p, 14), values: candidates(10000, 5000), sync: account_corruption::no_sync, min_accepted: 100 },
        Field { name: "variable_fee_control", account: pair.clone(), offset: 20, width: 4, signed: false, pool: |p| pair_u32(p, 20), values: candidates(10_000_000, 150_000), sync: account_corruption::no_sync, min_accepted: 100 },
    ];
    fields.push(Field { name: "protocol_share", account: pair, offset: 32, width: 2, signed: false, pool: |p| pair_u16(p, 32), values: candidates(2500, 0), sync: account_corruption::no_sync, min_accepted: 100 });
    let _ = base;
    Reader { name, accounts, decode: Box::new(move |a| meteora::decode(chain, pool, a, slot)), unread, optional: vec![], fields, byte_limit: 200 }
}

fn run(path: &str, name: &'static str) {
    let raw = std::fs::read_to_string(path).unwrap();
    let (chain, pool, accounts, slot) = load(&raw);
    let report = check(&reader(name, &chain, &pool, accounts, slot)).unwrap();
    println!("reader={name} {report:?}");
}

#[test]
fn meteora_orders_reader() {
    run(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/contracts/meteora-orders.json"),
        "meteora-orders",
    );
}

#[test]
fn meteora_orders_exact_out_reader() {
    run(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/contracts/meteora-orders-exact-out.json"),
        "meteora-orders-exact-out",
    );
}

#[test]
fn meteora_rewards_reader() {
    run(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/contracts/meteora-rewards.json"),
        "meteora-rewards",
    );
}

#[test]
fn meteora_token2022_reader() {
    run(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/contracts/meteora-token2022.json"),
        "meteora-token2022",
    );
}

#[test]
fn meteora_bitmap_reader() {
    let raw: Value = serde_json::from_str(include_str!("../../../test/contracts/meteora-bitmap.json")).unwrap();
    let decoder = &raw["decoder"];
    let row = &decoder["cases"][0];
    let cfg: PoolConfig = serde_json::from_value(row["config"].clone()).unwrap();
    let chain: Chain = serde_json::from_value(json!({"key":"solana:mainnet-beta","owner_service":"extreme","assignment_version":1,"genesis_hash":"5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d","rpc_urls":[],"confirmation_tag":"finalized","auto_reorg_window":64,"pools":[cfg]})).unwrap();
    let mut accounts = Accounts::new();
    for object in [&decoder["shared_accounts"], &row["accounts"]] {
        for (id, value) in object.as_object().unwrap() {
            accounts.insert(id.clone(), RpcAccount::decode(value).unwrap());
        }
    }
    let slot = row["pool"]["meteora"]["slot"].as_u64().unwrap();
    let report = check(&reader("meteora-bitmap", &chain, &cfg, accounts, slot)).unwrap();
    println!("reader=meteora-bitmap {report:?}");
}

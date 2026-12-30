#[path = "support/account_corruption.rs"]
mod account_corruption;

use account_corruption::{check, Accounts, Field, Reader, Unread};
use serde_json::Value;
use xone_config::{Chain, PoolConfig};
use xone_solana_ingest::{raydium::RpcAccount, raydium_clmm::decode_raydium_clmm};

fn fixture() -> (Chain, PoolConfig, Accounts, u64) {
    let raw: Value = serde_json::from_str(include_str!("../../../test/fixtures/solana/rayclmm-base.json")).unwrap();
    let pool: PoolConfig = serde_json::from_value(raw["pool_config"].clone()).unwrap();
    let chain: Chain = serde_json::from_value(serde_json::json!({
        "key": "solana:localnet", "owner_service": "extreme", "assignment_version": 1,
        "genesis_hash": "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d",
        "rpc_urls": [], "confirmation_tag": "finalized", "auto_reorg_window": 64,
        "pools": [pool]
    })).unwrap();
    let accounts = raw["rpc_accounts"].as_object().unwrap().iter()
        .map(|(id, value)| (id.clone(), RpcAccount::decode(value).unwrap()))
        .collect();
    (chain, pool, accounts, raw["metadata"]["bank_slot"].as_u64().unwrap())
}

fn values(width: usize, max: i128) -> Vec<i128> {
    let mut out = vec![0, 1, 2, 3, 7, 15, 31, 63, 127, 255, max.saturating_sub(1), max];
    for shift in [8, 16, 24, 32, 48, 63] {
        let n = 1i128 << shift;
        out.extend([n.saturating_sub(1), n, n.saturating_add(1)]);
    }
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for _ in 0..192 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        out.push(i128::from(state) & max.max(1));
    }
    if width == 16 { out.extend([u64::MAX as i128, i128::MAX]); }
    out.retain(|v| *v >= 0 && *v <= max);
    out.sort_unstable();
    out.dedup();
    out
}

#[test]
fn raydium_clmm_reader() {
    let (chain, pool, accounts, slot) = fixture();
    let state = pool.id.clone();
    let mut unread = vec![
        Unread { account: pool.accounts[3].clone(), bytes: 11..12, reason: "AmmConfig index alignment byte is not part of CLMM quote arithmetic" },
        Unread { account: pool.accounts[3].clone(), bytes: 12..20, reason: "疑点：AmmConfig trade-fee field is not read by this CLMM decoder path and is not copied into the quote state" },
        Unread { account: pool.accounts[3].clone(), bytes: 20..28, reason: "疑点：AmmConfig protocol-fee field is not read by this CLMM decoder path and is not copied into the quote state" },
        Unread { account: pool.accounts[3].clone(), bytes: 28..36, reason: "疑点：AmmConfig fund-fee field is not read by this CLMM decoder path and is not copied into the quote state" },
        Unread { account: pool.accounts[3].clone(), bytes: 36..42, reason: "AmmConfig reserved fee tail is not copied into CLMM quote state" },
        Unread { account: pool.accounts[3].clone(), bytes: 42..74, reason: "AmmConfig authority key bytes are deployment identity, not Pool quote output" },
        Unread { account: pool.accounts[3].clone(), bytes: 74..93, reason: "AmmConfig trailing authority bytes are not quote arithmetic" },
        Unread { account: state.clone(), bytes: 40..72, reason: "PoolState observation/authority pubkey group is not used in quote arithmetic" },
        Unread { account: state.clone(), bytes: 329..386, reason: "PoolState reserved fee configuration tail is not used after profile validation" },
        Unread { account: state.clone(), bytes: 518..547, reason: "PoolState reserved reward configuration tail is not used by static quote" },
        Unread { account: state.clone(), bytes: 693..715, reason: "PoolState reserved alignment tail is not used by static quote" },
        Unread { account: state.clone(), bytes: 861..883, reason: "PoolState reserved alignment tail is not used by static quote" },
        Unread { account: state.clone(), bytes: 1036..1058, reason: "PoolState reserved alignment tail is not used by static quote" },
        Unread { account: "HzD2cCXXT3UQNjMMY6kDv9w6gZ9qquSdfoGXrLL3LXx".into(), bytes: 12..13, reason: "Upgradeable-loader option byte is deployment metadata and not quote state" },
        Unread { account: "HzD2cCXXT3UQNjMMY6kDv9w6gZ9qquSdfoGXrLL3LXx".into(), bytes: 13..45, reason: "Upgradeable-loader authority pubkey payload is deployment metadata and not quote state" },
        Unread { account: "SysvarC1ock11111111111111111111111111111111".into(), bytes: 8..16, reason: "Clock epoch-start timestamp is not a CLMM quote field" },
        Unread { account: "SysvarC1ock11111111111111111111111111111111".into(), bytes: 24..32, reason: "Clock leader-schedule epoch is not a CLMM quote field" },
    ];
    for id in pool.accounts.iter().skip(1).take(2) {
        unread.push(Unread { account: id.clone(), bytes: 76..108, reason: "SPL vault delegate pubkey payload is ignored because the delegate COption tag is None" });
        unread.push(Unread { account: id.clone(), bytes: 113..121, reason: "SPL vault is_native payload is ignored because the non-native tag is None" });
        unread.push(Unread { account: id.clone(), bytes: 133..165, reason: "SPL vault close-authority payload is ignored because the COption tag is None" });
    }
    for id in pool.accounts.iter().skip(4).take(2) {
        unread.push(Unread { account: id.clone(), bytes: 0..4, reason: "SPL mint authority COption tag is bounded but does not affect the CLMM quote" });
        unread.push(Unread { account: id.clone(), bytes: 4..36, reason: "SPL mint authority pubkey payload is ignored when the authority COption is None" });
        unread.push(Unread { account: id.clone(), bytes: 36..44, reason: "SPL mint supply is not used by the CLMM quote" });
        unread.push(Unread { account: id.clone(), bytes: 46..50, reason: "SPL mint freeze-authority COption tag is bounded but does not affect the CLMM quote" });
        unread.push(Unread { account: id.clone(), bytes: 50..82, reason: "SPL mint freeze-authority payload is ignored when the freeze COption is None" });
    }
    for (id, account) in &accounts {
        if account.data.len() == 10240 {
            for at in (665..=9905).step_by(840) {
                unread.push(Unread {
                    account: id.clone(),
                    bytes: at..at + 1,
                    reason: "TickArray reserved bytes between tick records are not used by quote arithmetic",
                });
            }
        }
    }
    let reader = Reader {
        name: "raydium-clmm",
        accounts,
        decode: Box::new(move |a| decode_raydium_clmm(&chain, &pool, a, slot)),
        unread,
        optional: vec![],
        fields: vec![
            Field { name: "fee_growth_global0", account: state.clone(), offset: 277, width: 16, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().fee_growth_global0.to_string(), values: values(16, i128::MAX), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "fee_growth_global1", account: state.clone(), offset: 293, width: 16, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().fee_growth_global1.to_string(), values: values(16, i128::MAX), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "protocol_fees0", account: state.clone(), offset: 309, width: 8, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().protocol_fees0.to_string(), values: values(8, 1_000_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "protocol_fees1", account: state.clone(), offset: 317, width: 8, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().protocol_fees1.to_string(), values: values(8, 1_000_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "open_time", account: state.clone(), offset: 1080, width: 8, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().open_time.to_string(), values: values(8, 1_700_000_000), sync: account_corruption::no_sync, min_accepted: 100 },
            Field { name: "fund_fees0", account: state.clone(), offset: 1064, width: 8, signed: false, pool: |p| p.raydium_clmm.as_ref().unwrap().fund_fees0.to_string(), values: values(8, u64::MAX as i128), sync: account_corruption::no_sync, min_accepted: 100 },
        ],
        byte_limit: 300,
    };
    let report = check(&reader).unwrap();
    println!("reader=raydium-clmm {report:?}");
}

#[test]
fn raydium_clmm_extreme_tick_is_rejected() {
    let (chain, pool, mut accounts, slot) = fixture();
    accounts
        .get_mut(&pool.id)
        .unwrap()
        .data[269..273]
        .copy_from_slice(&i32::MAX.to_le_bytes());
    assert!(decode_raydium_clmm(&chain, &pool, &accounts, slot).is_err());
}

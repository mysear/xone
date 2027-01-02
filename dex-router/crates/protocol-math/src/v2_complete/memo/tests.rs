use super::*;
use crate::{quote_exact_in, quote_exact_out, v2_complete, work_budget::*};
use serde_json::json;
use std::time::{Duration, Instant};
use xone_domain::v2_swap::{ADAPTER, FACTORY_CODE_SHA256, PAIR_CODE_SHA256};

const BANK: u64 = 1790812800;

fn amount(n: u64) -> Amount {
    Amount(n.into())
}

fn pool() -> Pool {
    serde_json::from_value(json!({
        "chain_key":"evm:31337", "pool_id":format!("0x{}", "1".repeat(40)),
        "protocol":PROFILE, "token0":format!("0x{}", "2".repeat(40)),
        "token1":format!("0x{}", "3".repeat(40)), "reserve0":"1000", "reserve1":"2000",
        "fee_numerator":3, "fee_denominator":1000, "adapter_version":ADAPTER,
        "token_behavior":"standard", "v2":{
            "factory":format!("0x{}", "4".repeat(40)), "code_sha256":PAIR_CODE_SHA256,
            "swap":{
                "raw_balance0":"1000", "raw_balance1":"2000", "block_timestamp_last":BANK-100,
                "price0_cumulative_last":"0", "price1_cumulative_last":"0", "unlocked":true,
                "factory_code_sha256":FACTORY_CODE_SHA256, "bank_block_number":12,
                "bank_block_hash":format!("0x{}", "a".repeat(64)), "bank_unix_timestamp":BANK
            }
        }
    }))
    .unwrap()
}

fn scoped<T>(work: impl FnOnce() -> T) -> T {
    with_traversal_deadline(Instant::now() + Duration::from_secs(60), work)
}

#[test]
fn bank_hits_match_full_uncached_settlement_and_isolate_explicit_clocks() {
    let p = pool();
    scoped(|| {
        for zero in [true, false] {
            for n in [100, 101] {
                let a = amount(n);
                let first = quote_exact_in(&p, &a, zero).unwrap();
                let hit = quote_exact_in(&p.clone(), &a, zero).unwrap();
                let direct = v2_complete::quote_exact_in_at(&p, &a, zero, BANK).unwrap();
                assert!(first.next_pool.shares_storage(&hit.next_pool));
                assert!(!direct.next_pool.shares_storage(&hit.next_pool));
                assert_eq!(hit.amount_out, direct.amount_out);
                assert_eq!(hit.consumed_in, direct.consumed_in);
                assert_eq!(hit.remaining_in, direct.remaining_in);
                assert_eq!(hit.next_pool, direct.next_pool);

                let first = quote_exact_out(&p, &a, zero).unwrap();
                let hit = quote_exact_out(&p, &a, zero).unwrap();
                let direct = v2_complete::quote_exact_out(&p, &a, zero, BANK).unwrap();
                assert!(first.next_pool.shares_storage(&hit.next_pool));
                assert!(!direct.next_pool.shares_storage(&hit.next_pool));
                assert_eq!(hit.amount_in, direct.consumed_in);
                assert_eq!(hit.amount_out, direct.amount_out);
                assert_eq!(hit.next_pool, direct.next_pool);
            }
        }
        SOURCES.with_borrow(|s| assert_eq!(s.as_ref().unwrap()[0].settlements.len(), 8));
    });
}

#[test]
fn amount_hits_and_full_replays_share_one_slot_per_kind() {
    let p = pool();
    let a = amount(100);
    scoped(|| {
        for kind in [Kind::ExactIn, Kind::ExactOut] {
            let value = match kind {
                Kind::ExactIn => v2_complete::quote_exact_in_amount(&p, &a, true),
                Kind::ExactOut => v2_complete::quote_exact_out_amount(&p, &a, true),
            }
            .unwrap();
            let hit = || settle_amount(&p, &a, true, kind, || panic!("amount miss")).unwrap();
            assert_eq!(hit(), value);
            let full = match kind {
                Kind::ExactIn => v2_complete::quote_exact_in(&p, &a, true),
                Kind::ExactOut => v2_complete::quote_bank_exact_out(&p, &a, true),
            }
            .unwrap();
            let cached = settle(&p, &a, true, kind, || panic!("full miss")).unwrap();
            assert!(cached.next_pool.shares_storage(&full.next_pool));
            assert_eq!(hit(), value);
        }
        SOURCES.with_borrow(|s| assert_eq!(s.as_ref().unwrap()[0].settlements.len(), 2));
    });
}

#[test]
fn errors_donations_other_profiles_and_distinct_states_do_not_reuse() {
    let p = pool();
    let a = amount(100);
    scoped(|| {
        assert!(quote_exact_out(&p, &Amount::zero(), true).is_err());
        for side in [true, false] {
            let mut donated = p.clone();
            let s = donated.v2.as_mut().unwrap().swap.as_mut().unwrap();
            if side {
                s.raw_balance0 = amount(1001);
            } else {
                s.raw_balance1 = amount(2001);
            }
            quote_exact_in(&donated, &a, true).unwrap();
            quote_exact_out(&donated, &a, true).unwrap();
        }
        let mut other = p.clone();
        other.protocol = "pancake-v2".into();
        settle(&other, &a, true, Kind::ExactIn, || {
            v2_complete::quote_exact_in_at(&p, &a, true, BANK)
        })
        .unwrap();
        SOURCES.with_borrow(|s| assert!(s.as_ref().unwrap().is_empty()));
        let first = quote_exact_in(&p, &a, true).unwrap();
        let independent = quote_exact_in(&pool(), &a, true).unwrap();
        assert!(!first.next_pool.shares_storage(&independent.next_pool));
        let evolved = quote_exact_in(&first.next_pool, &a, true).unwrap();
        assert_ne!(evolved.next_pool, first.next_pool);
        let mut bad = p.clone();
        bad.fee_numerator = 4;
        assert!(quote_exact_in(&bad, &a, true).is_err());
        assert!(quote_exact_out(&bad, &a, true).is_err());
        bad = p.clone();
        bad.token_behavior = "unsupported".into();
        assert!(quote_exact_in(&bad, &a, true).is_err());
        SOURCES.with_borrow(|s| {
            let sources = s.as_ref().unwrap();
            assert!(sources[0].pool.shares_storage(&p));
            assert_eq!(sources[0].settlements.len(), 1);
        });
    });
}

#[test]
fn quote_scope_is_thread_local_and_restored_after_unwind() {
    let p = pool();
    let next = || quote_exact_in(&p, &amount(10), true).unwrap().next_pool;
    let first = scoped(|| {
        let original = next();
        assert!(std::panic::catch_unwind(|| scoped(|| {
            assert!(!original.shares_storage(&next()));
            panic!("unwind nested quote")
        }))
        .is_err());
        std::thread::scope(|threads| {
            let detached = threads.spawn(|| scoped(next)).join().unwrap();
            assert!(!original.shares_storage(&detached));
        });
        assert!(original.shares_storage(&next()));
        original
    });
    assert!(!first.shares_storage(&next()));
    assert!(!first.shares_storage(&scoped(next)));
    SOURCES.with_borrow(|s| assert!(s.is_none()));
}

#[test]
fn successful_entries_are_bounded_and_full_cache_remains_usable() {
    scoped(|| {
        let p = pool();
        for n in 1..=MAX_SWAPS + 1 {
            let a = amount(n as u64);
            let first = quote_exact_in(&p, &a, true).unwrap();
            let next = quote_exact_in(&p, &a, true).unwrap();
            assert_eq!(
                first.next_pool.shares_storage(&next.next_pool),
                n <= MAX_SWAPS
            );
        }
        for i in 1..=MAX_POOLS {
            let mut other = pool();
            other.pool_id = format!("0x{:040x}", 100 + i);
            let first = quote_exact_out(&other, &amount(10), true).unwrap();
            let next = quote_exact_out(&other, &amount(10), true).unwrap();
            assert_eq!(
                first.next_pool.shares_storage(&next.next_pool),
                i < MAX_POOLS
            );
        }
        SOURCES.with_borrow(|s| {
            let sources = s.as_ref().unwrap();
            assert_eq!(sources.len(), MAX_POOLS);
            assert_eq!(sources[0].settlements.len(), MAX_SWAPS);
        });
    });
}

#[test]
fn hot_cold_and_independent_snapshots_observe_the_same_budget_errors() {
    let p = pool();
    let independent = pool();
    assert!(!p.shares_storage(&independent));
    let assert_blocked = |expected: &str| {
        for (source, n) in [(&p, 100), (&p, 101), (&independent, 100)] {
            assert_eq!(
                quote_exact_in(source, &amount(n), true)
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(
                quote_exact_out(source, &amount(n), true)
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
    };
    let warmed = scoped(|| {
        let (result, usage) = with_traversal_budget(0, || {
            quote_exact_in(&p, &amount(100), true)?;
            quote_exact_out(&p, &amount(100), true)?;
            assert!(charge_traversal().is_err());
            assert_blocked("TRAVERSAL_BUDGET_EXHAUSTED");
            Ok(())
        })
        .unwrap();
        result.unwrap();
        assert!(usage.exhausted);
        assert_eq!(usage.consumed, 0);
        SOURCES.take()
    });
    with_traversal_deadline(Instant::now(), || {
        SOURCES.replace(warmed);
        assert_blocked("BUDGET_EXHAUSTED");
    });
}

#[test]
fn unscoped_v2_math_does_not_consume_or_require_traversal_budget() {
    let p = pool();
    let (result, usage) = with_traversal_budget(0, || {
        assert!(charge_traversal().is_err());
        quote_exact_in(&p, &amount(100), true)?;
        quote_exact_out(&p, &amount(100), true)?;
        Ok(())
    })
    .unwrap();
    result.unwrap();
    assert!(usage.exhausted);
    assert_eq!(usage.consumed, 0);
}

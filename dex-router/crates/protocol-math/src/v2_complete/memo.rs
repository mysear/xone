//! Successful bank-clock settlements within one synchronous quote.
use super::{Amount, Pool, Result, Swap, PROFILE};
use crate::work_budget;
use num_traits::ToPrimitive;
use std::{cell::RefCell, collections::BTreeMap};

const MAX_POOLS: usize = 8;
const MAX_SWAPS: usize = 64;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    ExactIn,
    ExactOut,
}

enum Cached {
    Full(Swap),
    Amount(Amount),
}

struct Source {
    // Pin the first successfully quoted state. COW writes must miss even
    // when pool ID, direction and requested amount are unchanged.
    pool: Pool,
    settlements: BTreeMap<(Kind, bool, u128), Cached>,
}

thread_local! {
    static SOURCES: RefCell<Option<Vec<Source>>> = const { RefCell::new(None) };
}

pub(crate) fn with_swap_cache<T>(calculate: impl FnOnce() -> T) -> T {
    struct Restore(Option<Vec<Source>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SOURCES.replace(self.0.take());
        }
    }
    let _restore = Restore(SOURCES.replace(Some(Vec::new())));
    calculate()
}

pub(super) fn settle(
    pool: &Pool,
    amount: &Amount,
    zero_for_one: bool,
    kind: Kind,
    calculate: impl FnOnce() -> Result<Swap>,
) -> Result<Swap> {
    cached(
        pool,
        amount,
        zero_for_one,
        kind,
        calculate,
        |entry| match entry {
            Cached::Full(swap) => Some(swap),
            Cached::Amount(_) => None,
        },
        Cached::Full,
    )
}

pub(super) fn settle_amount(
    pool: &Pool,
    amount: &Amount,
    zero_for_one: bool,
    kind: Kind,
    calculate: impl FnOnce() -> Result<Amount>,
) -> Result<Amount> {
    cached(
        pool,
        amount,
        zero_for_one,
        kind,
        calculate,
        |entry| match entry {
            Cached::Full(swap) => Some(match kind {
                Kind::ExactIn => &swap.amount_out,
                Kind::ExactOut => &swap.consumed_in,
            }),
            Cached::Amount(value) => Some(value),
        },
        Cached::Amount,
    )
}

fn cached<T: Clone>(
    pool: &Pool,
    amount: &Amount,
    zero_for_one: bool,
    kind: Kind,
    calculate: impl FnOnce() -> Result<T>,
    read: impl FnOnce(&Cached) -> Option<&T>,
    store: impl FnOnce(T) -> Cached,
) -> Result<T> {
    if SOURCES.with_borrow(Option::is_none)
        || pool.protocol != PROFILE
        || pool.token_behavior != "standard"
        || !pool
            .v2
            .as_ref()
            .and_then(|v| v.swap.as_ref())
            .is_some_and(|s| s.raw_balance0 == pool.reserve0 && s.raw_balance1 == pool.reserve1)
    {
        return calculate();
    }
    // Cache residency, capacity and snapshot identity must not affect errors.
    work_budget::check_math_deadline()?;
    work_budget::check_traversal_budget()?;
    // Standard V2 reserves fit in 112 bits. Never truncate oversized inputs.
    let Some(value) = amount.0.to_u128() else {
        return calculate();
    };
    let key = (kind, zero_for_one, value);
    let mut insert = false;
    let hit = SOURCES.with_borrow(|scope| {
        let sources = scope.as_ref()?;
        if let Some(source) = sources.iter().find(|s| s.pool.pool_id == pool.pool_id) {
            if !source.pool.shares_storage(pool) {
                return None;
            }
            let entry = source.settlements.get(&key);
            // A full replay can upgrade an amount-only slot even at capacity.
            insert = entry.is_some() || source.settlements.len() < MAX_SWAPS;
            return entry.and_then(read).cloned();
        }
        insert = sources.len() < MAX_POOLS;
        None
    });
    if let Some(result) = hit {
        return Ok(result);
    }
    let result = calculate()?;
    if insert {
        SOURCES.with_borrow_mut(|scope| {
            let sources = scope.as_mut().expect("active quote scope");
            let value = store(result.clone());
            if let Some(source) = sources.iter_mut().find(|s| s.pool.shares_storage(pool)) {
                source.settlements.insert(key, value);
            } else {
                sources.push(Source {
                    pool: pool.clone(),
                    settlements: BTreeMap::from([(key, value)]),
                });
            }
        });
    }
    Ok(result)
}

#[cfg(test)]
mod tests;

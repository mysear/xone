use std::cell::Cell;
use xone_domain::{err, Result};

pub const COUNTING_RULE: &str = "TICK_BIN_AND_BITMAP_LOOP_VISITS_INCLUDING_FAILED_PROBES";

#[derive(Clone, Copy, Debug)]
pub struct TraversalUsage {
    pub limit: u64,
    pub consumed: u64,
    pub exhausted: bool,
}

thread_local! {
    static ACTIVE: Cell<Option<TraversalUsage>> = const { Cell::new(None) };
}

struct Reset;

impl Drop for Reset {
    fn drop(&mut self) {
        ACTIVE.with(|active| active.set(None));
    }
}

/// Run synchronous protocol calculations with one cumulative traversal limit.
/// The closure must execute on this thread throughout its lifetime.
pub fn with_traversal_budget<T>(
    limit: u64,
    calculate: impl FnOnce() -> Result<T>,
) -> Result<(Result<T>, TraversalUsage)> {
    ACTIVE.with(|active| {
        if active.get().is_some() {
            return Err(err("NESTED_TRAVERSAL_BUDGET"));
        }
        active.set(Some(TraversalUsage {
            limit,
            consumed: 0,
            exhausted: false,
        }));
        let _reset = Reset;
        let result = calculate();
        let usage = active.get().expect("active traversal budget");
        Ok((result, usage))
    })
}

pub(crate) fn charge_traversal() -> Result<()> {
    ACTIVE.with(|active| {
        let Some(mut usage) = active.get() else {
            return Ok(());
        };
        if usage.consumed >= usage.limit {
            usage.exhausted = true;
            active.set(Some(usage));
            return Err(err("TRAVERSAL_BUDGET_EXHAUSTED"));
        }
        usage.consumed += 1;
        active.set(Some(usage));
        Ok(())
    })
}

pub fn traversal_usage() -> Option<TraversalUsage> {
    ACTIVE.with(Cell::get)
}

pub fn check_traversal_budget() -> Result<()> {
    if traversal_usage().is_some_and(|usage| usage.exhausted) {
        return Err(err("TRAVERSAL_BUDGET_EXHAUSTED"));
    }
    Ok(())
}

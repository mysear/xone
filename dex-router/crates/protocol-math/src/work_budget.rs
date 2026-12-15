use std::cell::Cell;
use std::time::Instant;
use xone_domain::{err, Result};

pub const COUNTING_RULE: &str = "TICK_BIN_AND_BITMAP_LOOP_VISITS_INCLUDING_FAILED_PROBES";

#[derive(Clone, Copy, Debug)]
pub struct TraversalUsage {
    pub limit: u64,
    pub consumed: u64,
    pub exhausted: bool,
}

thread_local! {
    static VISITS: Cell<Option<u64>> = const { Cell::new(None) };
    static ACTIVE: Cell<Option<TraversalUsage>> = const { Cell::new(None) };
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Count actual charged steps, independently of any optional traversal cap.
/// A rejected charge does not run the next loop iteration.
pub fn count_visits<T>(work: impl FnOnce() -> T, report: impl FnOnce(u64)) -> T {
    struct Scope<F: FnOnce(u64)>(Option<u64>, Option<F>);
    impl<F: FnOnce(u64)> Drop for Scope<F> {
        fn drop(&mut self) {
            if let (Some(count), Some(report)) = (VISITS.replace(self.0), self.1.take()) {
                report(count);
            }
        }
    }
    let _scope = Scope(VISITS.replace(Some(0)), Some(report));
    work()
}

/// Bound a synchronous quote's math loops even when its step limit is disabled.
pub fn with_traversal_deadline<T>(deadline: Instant, calculate: impl FnOnce() -> T) -> T {
    struct RestoreDeadline(Option<Instant>);
    impl Drop for RestoreDeadline {
        fn drop(&mut self) {
            DEADLINE.with(|current| current.set(self.0));
        }
    }
    DEADLINE.with(|current| {
        let previous = current.get();
        let _restore = RestoreDeadline(previous);
        current.set(Some(previous.map_or(deadline, |outer| outer.min(deadline))));
        crate::v2_complete::with_swap_cache(calculate)
    })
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

pub(crate) fn check_math_deadline() -> Result<()> {
    if DEADLINE.with(|deadline| deadline.get().is_some_and(|until| Instant::now() >= until)) {
        return Err(err("BUDGET_EXHAUSTED"));
    }
    Ok(())
}

pub(crate) fn charge_traversal() -> Result<()> {
    check_math_deadline()?;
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
    })?;
    if let Some(count) = VISITS.get() {
        VISITS.set(Some(count.saturating_add(1)));
    }
    Ok(())
}

pub fn traversal_usage() -> Option<TraversalUsage> {
    ACTIVE.with(Cell::get)
}

struct RestoreCeiling(TraversalUsage);

impl Drop for RestoreCeiling {
    fn drop(&mut self) {
        ACTIVE.with(|active| {
            let current = active.get().expect("active traversal phase");
            active.set(Some(TraversalUsage {
                limit: self.0.limit,
                consumed: current.consumed,
                exhausted: self.0.exhausted || (current.exhausted && current.limit == self.0.limit),
            }));
        });
    }
}

/// Limit additional work in a phase while retaining all consumed work in
/// the enclosing request. Restores the enclosing ceiling even on unwind.
pub fn with_traversal_phase<T>(
    additional_steps: u64,
    calculate: impl FnOnce() -> T,
) -> (T, Option<TraversalUsage>) {
    ACTIVE.with(|active| {
        let Some(previous) = active.get() else {
            return (calculate(), None);
        };
        let _restore = RestoreCeiling(previous);
        active.set(Some(TraversalUsage {
            limit: previous
                .limit
                .min(previous.consumed.saturating_add(additional_steps)),
            ..previous
        }));
        let result = calculate();
        (result, active.get())
    })
}

pub fn check_traversal_budget() -> Result<()> {
    if traversal_usage().is_some_and(|usage| usage.exhausted) {
        return Err(err("TRAVERSAL_BUDGET_EXHAUSTED"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visits_ignore_optional_budget_configuration_and_exclude_denied_work() {
        let mut measured = 0;
        count_visits(
            || {
                charge_traversal().unwrap();
                let (result, usage) = with_traversal_budget(1, || {
                    charge_traversal()?;
                    charge_traversal()
                })
                .unwrap();
                assert_eq!(result.unwrap_err().0, "TRAVERSAL_BUDGET_EXHAUSTED");
                assert_eq!(usage.consumed, 1);
                charge_traversal().unwrap();
            },
            |n| measured = n,
        );
        assert_eq!(measured, 3);
        assert!(VISITS.get().is_none());
    }

    #[test]
    fn search_cutoff_leaves_reserved_work_for_allocation() {
        let (result, total) = with_traversal_budget(2, || {
            let (result, phase) = with_traversal_phase(1, || {
                charge_traversal()?;
                charge_traversal()
            });
            assert!(result.is_err());
            assert!(phase.unwrap().exhausted);
            check_traversal_budget()?;
            charge_traversal()?;
            charge_traversal()
        })
        .unwrap();
        assert_eq!(result.unwrap_err().0, "TRAVERSAL_BUDGET_EXHAUSTED");
        assert_eq!(total.consumed, 2);
        assert!(total.exhausted);
        assert!(traversal_usage().is_none());
    }
}

//! Test-only compatibility shim for standalone `#[path]` module tests.
//!
//! `work_budget.rs` calls the production crate's `v2_complete::with_swap_cache`.
//! These tests compile that source file directly, so their crate root has no
//! production `v2_complete` module. The standalone tests do not need the cache.
pub fn with_swap_cache<T>(calculate: impl FnOnce() -> T) -> T {
    calculate()
}

//! Fixed-seed independent randomized differential tests for bin and CPMM protocols.
//!
//! Existing fixed corpus coverage is in `lfj_differential.rs`, `infinity_bin*.rs`,
//! and `trident` has no prior randomized corpus. References stay in this test tree.
#[path = "bins_random_differential/infinity_bin.rs"]
mod infinity_bin;
#[path = "bins_random_differential/lfj.rs"]
mod lfj;
#[path = "bins_random_differential/trident.rs"]
mod trident;

//! Independent randomized differential coverage for the Solana AMMs.
//!
//! Each protocol module owns an integer reference model.  The fixture files are
//! only used as account-layout templates.  A fresh pool snapshot is selected for
//! every sample and the numeric state is varied by the module before quoting.
#[path = "solana_amm_random_differential/meteora.rs"]
mod meteora;
#[path = "solana_amm_random_differential/raydium.rs"]
mod raydium;

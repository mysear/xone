pub mod assembly;
mod block_commit;
pub mod meteora;
pub mod orca;
pub mod pump;
pub mod raydium;
pub mod raydium_clmm;
pub mod rpc;
pub mod service;
pub mod session;
pub mod store;

pub mod source_wal;

pub mod async_frame_wal;
mod decoder_failures;
pub mod scope;
pub mod stream;
pub mod yellowstone;

pub mod bank_manifest;
pub mod manifest_recovery;

pub mod owner_scope;

mod committed_stream_source;
mod segment_audit;
mod storage_bytes;
mod wal_segments;
pub use committed_stream_source::verify_committed_stream_source;
pub use segment_audit::{
    verify_archived_bank, verify_archived_bank_pair, verify_archived_scope_handoff,
    verify_archived_segment, ArchivedBankPin,
};
pub use service::verify_discovery_export;

#[cfg(test)]
extern crate self as xone_solana_ingest;

#[cfg(test)]
#[path = "../tests/support/owner_baseline.rs"]
mod owner_baseline;

mod token_program;

#[path = "service_checkpoint_remote.rs"]
mod checkpoint_remote;
mod history_projection;
mod history_transaction;
pub mod history_queue;
pub mod history_runtime;
mod transaction_signatures;

#[cfg(test)]
#[path = "random_store_model_tests.rs"]
mod random_store_model_tests;

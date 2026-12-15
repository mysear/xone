use super::Store;
use rocksdb::{properties, statistics::Ticker};
use std::fmt::Write;

impl Store {
    // Counters are local to a single open session. A failed reopen leaves
    // OwnerDb empty, so do not dereference it or emit the old session's data.
    fn storage_metrics(&self) -> Option<[(&'static str, u64); 8]> {
        let db = self.db.0.as_ref()?;
        let property = |name| db.property_int_value(name).ok().flatten();
        let bytes = |ticker| self.statistics.get_ticker_count(ticker);
        Some([
            ("wal_written_bytes_total", bytes(Ticker::WalFileBytes)),
            ("flush_written_bytes_total", bytes(Ticker::FlushWriteBytes)),
            (
                "compaction_read_bytes_total",
                bytes(Ticker::CompactReadBytes),
            ),
            (
                "compaction_written_bytes_total",
                bytes(Ticker::CompactWriteBytes),
            ),
            (
                "flushes_in_progress",
                property(properties::NUM_RUNNING_FLUSHES)?,
            ),
            (
                "compactions_in_progress",
                property(properties::NUM_RUNNING_COMPACTIONS)?,
            ),
            ("sst_bytes", property(properties::TOTAL_SST_FILES_SIZE)?),
            (
                "compaction_debt_bytes",
                property(properties::ESTIMATE_PENDING_COMPACTION_BYTES)?,
            ),
        ])
    }

    pub(crate) fn append_storage_metrics(&self, output: &mut String, chain: &str) {
        let sample = self.storage_metrics();
        let _ = writeln!(
            output,
            "xone_rocksdb_metrics_available{{chain={chain:?}}} {}",
            u8::from(sample.is_some())
        );
        if let Some(values) = sample {
            for (name, value) in values {
                let _ = writeln!(output, "xone_rocksdb_{name}{{chain={chain:?}}} {value}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storage_metrics_follow_wal_flush_compaction_and_reopen() {
        let path = std::env::temp_dir().join(format!(
            "xone-storage-metrics-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut store = Store::open(&path, "chain-parser-rust", 1).unwrap();
        let sample = |store: &Store| {
            store
                .storage_metrics()
                .unwrap()
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let initial = sample(&store);
        assert!(initial["wal_written_bytes_total"] > 0);
        assert_eq!(initial["sst_bytes"], 0);
        // Two versions of one key alone may be moved as disjoint internal
        // sequence ranges. Span multiple keys in both files to require a merge.
        for value in [1u8, 2] {
            for key in [b"metrics/key", b"metrics/end"] {
                store.db.put(key, [value; 8192]).unwrap();
            }
            store.db.flush().unwrap();
        }
        let flushed = sample(&store);
        assert!(flushed["wal_written_bytes_total"] > initial["wal_written_bytes_total"]);
        assert!(flushed["flush_written_bytes_total"] > 0);
        assert!(flushed["sst_bytes"] > 0);
        store.db.compact_range(None::<&[u8]>, None::<&[u8]>);
        let merged = sample(&store);
        assert!(merged["compaction_read_bytes_total"] > 0);
        assert!(merged["compaction_written_bytes_total"] > 0);
        assert_eq!(
            store.db.get(b"metrics/key").unwrap().unwrap(),
            vec![2; 8192]
        );

        drop(store.db.0.take());
        let mut output = String::new();
        store.append_storage_metrics(&mut output, "solana:mainnet-beta");
        assert_eq!(
            output,
            "xone_rocksdb_metrics_available{chain=\"solana:mainnet-beta\"} 0\n"
        );
        store.reopen().unwrap();
        let reopened = sample(&store);
        assert!(reopened["wal_written_bytes_total"] < merged["wal_written_bytes_total"]);
        assert_eq!(reopened["compaction_written_bytes_total"], 0);
        assert!(reopened["sst_bytes"] > 0);
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }
}

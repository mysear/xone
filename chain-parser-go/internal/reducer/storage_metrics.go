package reducer

import "time"

// StorageMetrics is one Pebble sample for the online store. Counters belong
// to this database instance, not to the lifetime of the chain.
type StorageMetrics struct {
	WALBytesWritten      uint64
	WALDiskBytes         uint64 // Live and obsolete WAL files.
	FlushCount           int64
	FlushInProgress      int64
	CompactionCount      int64
	CompactionInProgress int64
	CompactionDuration   time.Duration // Includes elapsed time of active compactions.
	CompactionDebtBytes  uint64
	DiskBytes            uint64
}

// StorageMetrics pins the DB against Close only while collecting the sample.
// A closed store has no sample, even if its files remain on disk.
func (s *Store) StorageMetrics() (StorageMetrics, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.db == nil {
		return StorageMetrics{}, false
	}
	m := s.db.Metrics()
	return StorageMetrics{
		WALBytesWritten:      m.WAL.BytesWritten,
		WALDiskBytes:         m.WAL.PhysicalSize + m.WAL.ObsoletePhysicalSize,
		FlushCount:           m.Flush.Count,
		FlushInProgress:      m.Flush.NumInProgress,
		CompactionCount:      m.Compact.Count,
		CompactionInProgress: m.Compact.NumInProgress,
		CompactionDuration:   m.Compact.Duration,
		CompactionDebtBytes:  m.Compact.EstimatedDebt,
		DiskBytes:            m.DiskSpaceUsage(),
	}, true
}

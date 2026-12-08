package reducer

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"

	"github.com/cockroachdb/pebble"
	"xone/chain-parser-go/internal/journal"
)

var (
	standbyCheckpointKey = []byte("standby.checkpoint")
	standbyUnitKey       = []byte("standby.unit")
)

type StandbyCheckpoint struct {
	TopicID     string
	BeginOffset int64
	Cursor      journal.Cursor
	Unit        journal.Unit
}

type standbyCheckpointMetadata struct {
	Version     uint32         `json:"version"`
	TopicID     string         `json:"topic_id"`
	BeginOffset int64          `json:"begin_offset"`
	Cursor      journal.Cursor `json:"cursor"`
	UnitSHA256  string         `json:"unit_sha256"`
}

func (m standbyCheckpointMetadata) valid() bool {
	var zero [16]byte
	id, err := hex.DecodeString(m.TopicID)
	return m.Version == 1 && err == nil && len(id) == len(zero) && [16]byte(id) != zero &&
		m.Cursor.Topic != "" && m.Cursor.Partition == 0 && m.BeginOffset >= 0 && m.Cursor.Offset > m.BeginOffset
}

func (s *Store) LoadStandbyCheckpoint(maxBytes int) (*StandbyCheckpoint, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed || s.failed {
		return nil, errors.New("STANDBY_STORE_UNAVAILABLE")
	}
	info, closeInfo, err := s.db.Get(standbyCheckpointKey)
	if errors.Is(err, pebble.ErrNotFound) {
		return nil, nil
	}
	if err != nil {
		return nil, errors.New("STANDBY_CHECKPOINT_READ")
	}
	defer closeInfo.Close()
	var metadata standbyCheckpointMetadata
	if len(info) > 4096 || json.Unmarshal(info, &metadata) != nil || !metadata.valid() {
		return nil, errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	raw, closeUnit, err := s.db.Get(standbyUnitKey)
	if err != nil {
		return nil, errors.New("STANDBY_CHECKPOINT_READ")
	}
	defer closeUnit.Close()
	if len(raw) > maxBytes || len(raw) == 0 {
		return nil, errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	digest := sha256.Sum256(raw)
	if hex.EncodeToString(digest[:]) != metadata.UnitSHA256 {
		return nil, errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	unit, err := journal.DecodeUnit(raw)
	ref := unit.Snapshot.Reference
	if err != nil || ref.OwnerAssignmentVersion == 0 || ref.OwnerAssignmentVersion > s.assignment ||
		ref.OwnerAssignmentVersion == s.assignment && ref.OwnerService != s.owner ||
		unit.Snapshot.Validate(ref.OwnerService, ref.OwnerAssignmentVersion) != nil {
		return nil, errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	return &StandbyCheckpoint{TopicID: metadata.TopicID, BeginOffset: metadata.BeginOffset, Cursor: metadata.Cursor, Unit: unit}, nil
}

// SaveStandbyCheckpoint stores the complete unit and its exact Kafka cursor in
// one synced batch. The mirror has no effect on active state or prepared units.
func (s *Store) SaveStandbyCheckpoint(ctx context.Context, next StandbyCheckpoint, maxBytes int) error {
	metadata := standbyCheckpointMetadata{Version: 1, TopicID: next.TopicID, BeginOffset: next.BeginOffset, Cursor: next.Cursor}
	if !metadata.valid() || next.Unit.Snapshot.Validate(s.owner, s.assignment) != nil {
		return errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	raw, err := journal.EncodeUnit(next.Unit)
	if err != nil || len(raw) == 0 || len(raw) > maxBytes {
		return errors.New("STANDBY_CHECKPOINT_INVALID")
	}
	digest := sha256.Sum256(raw)
	metadata.UnitSHA256 = hex.EncodeToString(digest[:])
	info, err := json.Marshal(metadata)
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	if s.closed || s.failed {
		return errors.New("STANDBY_STORE_UNAVAILABLE")
	}
	batch := s.db.NewBatch()
	defer batch.Close()
	if err = batch.Set(standbyUnitKey, raw, nil); err != nil {
		return errors.New("STANDBY_CHECKPOINT_WRITE")
	}
	if err = batch.Set(standbyCheckpointKey, info, nil); err != nil {
		return errors.New("STANDBY_CHECKPOINT_WRITE")
	}
	if err = batch.Commit(pebble.Sync); err != nil {
		return errors.New("STANDBY_CHECKPOINT_WRITE")
	}
	return nil
}

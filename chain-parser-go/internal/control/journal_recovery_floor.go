package control

import (
	"context"
	"encoding/json"
	"errors"
	"math"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/domain"
)

var ErrCommittedRecoveryFloorMissing = errors.New("JOURNAL_COMMITTED_FLOOR_MISSING")

// JournalRecoveryFloor records the proof supplied by the last successful
// publication, without restoring the expired Unit or its pool state.
type JournalRecoveryFloor struct {
	Reference         domain.SnapshotRef           `json:"reference"`
	Kind              string                       `json:"kind"`
	Source            string                       `json:"source"`
	HistoryGaps       []domain.Gap                 `json:"history_gaps"`
	HistoryGapArchive *domain.HistoryGapArchiveRef `json:"history_gap_archive,omitempty"`
	TopicID           string                       `json:"topic_id"`
	NextOffset        int64                        `json:"next_offset"`
}

func (f JournalRecoveryFloor) valid() bool {
	switch f.Kind {
	case "ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_BEGIN", "REORG_COMMIT", "ONLINE_SCOPE_REVOKED":
	default:
		return false
	}
	r := f.Reference
	_, err := domain.RefToProto(r)
	return err == nil && r.SchemaVersion == domain.SchemaVersion && r.JournalSeq > 0 && r.WriterEpoch > 0 &&
		r.OnlineGeneration > 0 && r.CanonicalEpoch > 0 && r.OwnerAssignmentVersion > 0 && f.NextOffset >= 3 && f.NextOffset < math.MaxInt64
}

// CommitWithRecoveryFloor projects Kafka's acknowledged Unit and its physical
// cursor in the same update as the registry's committed sequence.
func (p *Postgres) CommitWithRecoveryFloor(ctx context.Context, l Lease, topic string, floor JournalRecoveryFloor) error {
	if !floor.valid() {
		return errors.New("CONTROL_COMMIT_RECOVERY_FLOOR_INVALID")
	}
	if floor.HistoryGaps == nil {
		floor.HistoryGaps = []domain.Gap{}
	}
	raw, err := json.Marshal(floor)
	if err != nil {
		return errors.New("CONTROL_COMMIT_RECOVERY_FLOOR_INVALID")
	}
	return p.commitProjection(ctx, l, floor.Reference, raw, topic, floor.TopicID)
}

// ReadJournalRecoveryFloor is scoped to the current lease and the existing
// physical binding. An absent or superseded projection grants no recovery.
func (p *Postgres) ReadJournalRecoveryFloor(ctx context.Context, l Lease, topic, topicID string) (JournalRecoveryFloor, error) {
	var floor JournalRecoveryFloor
	var raw []byte
	err := p.pool.QueryRow(ctx, `
		SELECT l.journal_recovery_floor FROM xone.chain_lease l
		JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		JOIN xone.chain_journal_binding b ON b.chain_key=l.chain_key
		WHERE `+writableSession+` AND l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.journal_seq=$4
		  AND l.expires_at>clock_timestamp() AND r.owner_service=$5 AND r.assignment_version=$6
		  AND b.topic_name=$7 AND replace(b.topic_id::text,'-','')=$8
	`, l.Chain, l.Holder, int64(l.WriterEpoch), int64(l.JournalSeq), l.Owner, int64(l.Assignment), topic, topicID).Scan(&raw)
	if errors.Is(err, pgx.ErrNoRows) || err == nil && len(raw) == 0 {
		return floor, ErrCommittedRecoveryFloorMissing
	}
	if err != nil {
		return floor, errors.New("CONTROL_READ_RECOVERY_FLOOR")
	}
	if json.Unmarshal(raw, &floor) != nil || floor.HistoryGaps == nil || !floor.valid() ||
		floor.TopicID != topicID || floor.Reference.Block.ChainKey != l.Chain ||
		floor.Reference.JournalSeq != l.JournalSeq || floor.Reference.WriterEpoch >= l.WriterEpoch ||
		floor.Reference.OnlineGeneration > l.Generation || floor.Reference.CanonicalEpoch > l.CanonicalEpoch {
		return JournalRecoveryFloor{}, ErrCommittedRecoveryFloorMissing
	}
	if _, err := p.CheckJournalAssignment(ctx, l, floor.Reference); err != nil {
		return JournalRecoveryFloor{}, err
	}
	return floor, nil
}

package control

import (
	"context"
	"errors"
	"math"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/domain"
)

// ObserveCommittedHolder reads the live lease and its exact journal projection.
// It neither acquires nor renews authority.
func (p *Postgres) ObserveCommittedHolder(ctx context.Context, ref domain.SnapshotRef) (string, error) {
	if domain.ValidateChain(ref.Block.ChainKey) != nil ||
		(ref.OwnerService != "chain-parser-go" && ref.OwnerService != "chain-parser-rust") {
		return "", errors.New("CONTROL_READ_REFERENCE_RANGE")
	}
	for _, n := range []uint64{ref.OwnerAssignmentVersion, ref.WriterEpoch, ref.OnlineGeneration, ref.CanonicalEpoch, ref.JournalSeq} {
		if n == 0 || n > math.MaxInt64 {
			return "", errors.New("CONTROL_READ_REFERENCE_RANGE")
		}
	}
	var holder string
	err := p.pool.QueryRow(ctx, `
		SELECT l.holder
		FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		WHERE l.chain_key=$1 AND r.owner_service=$2 AND r.assignment_version=$3
		  AND l.writer_epoch=$4 AND l.canonical_epoch=$5 AND l.online_generation=$6
		  AND l.journal_seq=$7 AND l.expires_at>clock_timestamp()
	`, ref.Block.ChainKey, ref.OwnerService, int64(ref.OwnerAssignmentVersion), int64(ref.WriterEpoch),
		int64(ref.CanonicalEpoch), int64(ref.OnlineGeneration), int64(ref.JournalSeq)).Scan(&holder)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", errors.New("CONTROL_COMMITTED_CHECKPOINT_NOT_CURRENT")
	}
	if err != nil {
		return "", errors.New("CONTROL_UNAVAILABLE")
	}
	if holder == "" {
		return "", errors.New("CONTROL_LEASE_CORRUPT")
	}
	return holder, nil
}

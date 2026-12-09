package control

import (
	"context"
	"errors"
	"math"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/domain"
)

var ErrCommittedCheckpointNotCurrent = errors.New("CONTROL_COMMITTED_CHECKPOINT_NOT_CURRENT")

// CommittedProjection is the chain's current unexpired lease and committed
// journal watermark. It does not attest the Kafka Unit or its block identity.
type CommittedProjection struct {
	ChainKey, OwnerService, Holder string
	Assignment, WriterEpoch        uint64
	CanonicalEpoch, Generation     uint64
	JournalSeq                     uint64
}

func (o CommittedProjection) Matches(ref domain.SnapshotRef) bool {
	return ref.Block.ChainKey == o.ChainKey && ref.OwnerService == o.OwnerService &&
		ref.OwnerAssignmentVersion == o.Assignment && ref.WriterEpoch == o.WriterEpoch &&
		ref.CanonicalEpoch == o.CanonicalEpoch && ref.OnlineGeneration == o.Generation && ref.JournalSeq == o.JournalSeq
}

// ObserveCommittedProjection samples the unexpired holder and registry on the
// current PostgreSQL primary in one SELECT. The connection may be read-only.
func (p *Postgres) ObserveCommittedProjection(ctx context.Context, chain string) (CommittedProjection, error) {
	if domain.ValidateChain(chain) != nil {
		return CommittedProjection{}, errors.New("CONTROL_READ_REFERENCE_RANGE")
	}
	projection := CommittedProjection{ChainKey: chain}
	var assignment, writer, canonical, generation, sequence int64
	err := p.pool.QueryRow(ctx, `
		SELECT r.owner_service,l.holder,r.assignment_version,l.writer_epoch,
		       l.canonical_epoch,l.online_generation,l.journal_seq
		FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		WHERE l.chain_key=$1 AND NOT pg_catalog.pg_is_in_recovery()
		  AND l.expires_at>clock_timestamp() AND l.journal_seq>0
	`, chain).Scan(&projection.OwnerService, &projection.Holder, &assignment, &writer, &canonical, &generation, &sequence)
	if errors.Is(err, pgx.ErrNoRows) {
		return CommittedProjection{}, ErrCommittedCheckpointNotCurrent
	}
	if err != nil {
		return CommittedProjection{}, errors.New("CONTROL_UNAVAILABLE")
	}
	if projection.Holder == "" || (projection.OwnerService != "chain-parser-go" && projection.OwnerService != "chain-parser-rust") ||
		assignment <= 0 || writer <= 0 || canonical <= 0 || generation <= 0 || sequence <= 0 {
		return CommittedProjection{}, errors.New("CONTROL_LEASE_CORRUPT")
	}
	projection.Assignment, projection.WriterEpoch = uint64(assignment), uint64(writer)
	projection.CanonicalEpoch, projection.Generation, projection.JournalSeq = uint64(canonical), uint64(generation), uint64(sequence)
	return projection, nil
}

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
		return "", ErrCommittedCheckpointNotCurrent
	}
	if err != nil {
		return "", errors.New("CONTROL_UNAVAILABLE")
	}
	if holder == "" {
		return "", errors.New("CONTROL_LEASE_CORRUPT")
	}
	return holder, nil
}

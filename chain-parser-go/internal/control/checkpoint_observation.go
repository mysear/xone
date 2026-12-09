package control

import (
	"context"
	"errors"
	"math"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/domain"
)

var ErrCommittedCheckpointNotCurrent = errors.New("CONTROL_COMMITTED_CHECKPOINT_NOT_CURRENT")

// CommittedProjection is the chain's current unexpired lease, immutable journal
// binding, and committed watermark. The Kafka Unit must be observed separately.
type CommittedProjection struct {
	ChainKey, OwnerService, Holder string
	Topic, TopicID                 string
	Assignment, WriterEpoch        uint64
	CanonicalEpoch, Generation     uint64
	JournalSeq                     uint64
}

func (o CommittedProjection) Matches(ref domain.SnapshotRef) bool {
	return ref.Block.ChainKey == o.ChainKey && ref.OwnerService == o.OwnerService &&
		ref.OwnerAssignmentVersion == o.Assignment && ref.WriterEpoch == o.WriterEpoch &&
		ref.CanonicalEpoch == o.CanonicalEpoch && ref.OnlineGeneration == o.Generation && ref.JournalSeq == o.JournalSeq
}

// ObserveCommittedProjection samples the unexpired holder, registry and topic
// binding on the PostgreSQL primary in one SELECT. The connection may be read-only.
func (p *Postgres) ObserveCommittedProjection(ctx context.Context, chain string) (CommittedProjection, error) {
	if domain.ValidateChain(chain) != nil {
		return CommittedProjection{}, errors.New("CONTROL_READ_REFERENCE_RANGE")
	}
	projection := CommittedProjection{ChainKey: chain}
	var assignment, writer, canonical, generation, sequence int64
	err := p.pool.QueryRow(ctx, `
		SELECT r.owner_service,l.holder,r.assignment_version,l.writer_epoch,
		       l.canonical_epoch,l.online_generation,l.journal_seq,
		       j.topic_name,pg_catalog.replace(j.topic_id::text,'-','')
		FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		JOIN xone.chain_journal_binding j ON j.chain_key=l.chain_key
		WHERE l.chain_key=$1 AND NOT pg_catalog.pg_is_in_recovery()
		  AND l.expires_at>clock_timestamp() AND l.journal_seq>0
		`, chain).Scan(&projection.OwnerService, &projection.Holder, &assignment, &writer, &canonical, &generation, &sequence,
		&projection.Topic, &projection.TopicID)
	if errors.Is(err, pgx.ErrNoRows) {
		return CommittedProjection{}, ErrCommittedCheckpointNotCurrent
	}
	if err != nil {
		return CommittedProjection{}, errors.New("CONTROL_UNAVAILABLE")
	}
	if projection.Holder == "" || (projection.OwnerService != "chain-parser-go" && projection.OwnerService != "chain-parser-rust") ||
		assignment <= 0 || writer <= 0 || canonical <= 0 || generation <= 0 || sequence <= 0 ||
		projection.Topic == "" || len(projection.TopicID) != 32 || projection.TopicID == "00000000000000000000000000000000" {
		return CommittedProjection{}, errors.New("CONTROL_LEASE_CORRUPT")
	}
	projection.Assignment, projection.WriterEpoch = uint64(assignment), uint64(writer)
	projection.CanonicalEpoch, projection.Generation, projection.JournalSeq = uint64(canonical), uint64(generation), uint64(sequence)
	return projection, nil
}

// ObserveCommittedHolder reads the live lease and its exact journal projection.
// It neither acquires nor renews authority.
func (p *Postgres) ObserveCommittedHolder(ctx context.Context, ref domain.SnapshotRef) (string, error) {
	projection, err := p.ObserveCommittedJournal(ctx, ref)
	return projection.Holder, err
}

// ObserveCommittedJournal checks the exact reference against the sampled lease
// projection and returns its immutable journal binding.
func (p *Postgres) ObserveCommittedJournal(ctx context.Context, ref domain.SnapshotRef) (CommittedProjection, error) {
	if domain.ValidateChain(ref.Block.ChainKey) != nil ||
		(ref.OwnerService != "chain-parser-go" && ref.OwnerService != "chain-parser-rust") {
		return CommittedProjection{}, errors.New("CONTROL_READ_REFERENCE_RANGE")
	}
	for _, n := range []uint64{ref.OwnerAssignmentVersion, ref.WriterEpoch, ref.OnlineGeneration, ref.CanonicalEpoch, ref.JournalSeq} {
		if n == 0 || n > math.MaxInt64 {
			return CommittedProjection{}, errors.New("CONTROL_READ_REFERENCE_RANGE")
		}
	}
	projection, err := p.ObserveCommittedProjection(ctx, ref.Block.ChainKey)
	if err != nil {
		return CommittedProjection{}, err
	}
	if !projection.Matches(ref) {
		return CommittedProjection{}, ErrCommittedCheckpointNotCurrent
	}
	return projection, nil
}

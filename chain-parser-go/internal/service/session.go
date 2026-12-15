package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"sync"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

var errFinalizedBaselineBehind = errors.New("FINALIZED_BASELINE_BEHIND")

type writerAuthority interface {
	Renew(context.Context, control.Lease, uint64) (control.Lease, error)
	Check(context.Context, control.Lease, uint64) error
	AllocateBaseline(context.Context, control.Lease, domain.SnapshotRef) (control.Lease, error)
	CommitWithRecoveryFloor(context.Context, control.Lease, string, control.JournalRecoveryFloor) error
	Release(context.Context, control.Lease) error
}
type writerSession struct {
	recovery          *committedBaseline
	policy            scopePolicy
	checkpointNotices *sync.Map
	pg                writerAuthority
	lease             control.Lease
	kafka             *journal.Kafka
	store             *reducer.Store
	cfg               *config.Snapshot
	chain             config.Chain
	floor             domain.SnapshotRef
	expiredFloor      *control.JournalRecoveryFloor
	takeover          bool
	reorgUnresolved   string
	renewed           time.Time
}

func (s *Service) openSession(ctx context.Context, ch config.Chain) (*writerSession, error) {
	store := s.stores[ch.Key]
	if e := store.CheckOwnerStorage(); e != nil {
		return nil, e
	}
	kcfg := s.cfg.Config.Journal.Kafka
	transport, e := s.cfg.KafkaTLS()
	if e != nil {
		return nil, e
	}
	pg := s.control
	timeout, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Control.RenewalMS)*time.Millisecond)
	defer cancel()
	if e := pg.Project(timeout, ch.Key, ch.Owner, ch.Assignment, s.cfg.PublicHash, s.cfg.Release); e != nil {
		return nil, e
	}
	acquireStarted := time.Now()
	lease, e := pg.Acquire(timeout, ch.Key, ch.Owner, ch.Assignment, s.cfg.Config.Control.InstanceID, s.cfg.Config.Control.LeaseTTLMS)
	if e != nil {
		return nil, e
	}
	store.Suspend()
	initialized := false
	defer func() {
		if initialized {
			return
		}
		// Acquisition succeeded but no usable session was returned. The caller
		// cannot close it, and its source context may already be canceled.
		cleanup, stop := context.WithTimeout(context.Background(), time.Second)
		defer stop()
		_ = pg.Release(cleanup, lease)
	}()
	if e = s.actor(ch.Key).stopStandby(timeout); e != nil {
		return nil, e
	}
	// Read the durable prepare after stopping the mirror. A local read or
	// storage-health error here must not start a producer that fences peers.
	pending, e := store.Prepared()
	if e != nil {
		return nil, e
	}
	kctx, kcancel := context.WithTimeout(ctx, time.Duration(kcfg.TransactionTimeoutMS)*time.Millisecond)
	defer kcancel()
	producer, e := journal.OpenKafka(kctx, kcfg.Brokers, kcfg.Topics[ch.Key], fmt.Sprintf("xone.canonical.%s", ch.Key), kcfg.ChunkBytes, s.cfg.Config.Journal.MaxBytes, kcfg.MaxTailRecords, time.Duration(kcfg.TransactionTimeoutMS)*time.Millisecond, transport)
	if e != nil {
		return nil, e
	}
	defer func() {
		if !initialized {
			producer.Close()
		}
	}()
	if e = producer.RequireTopicID(); e != nil {
		return nil, e
	}
	session := &writerSession{checkpointNotices: &s.checkpointNotices, pg: pg, lease: lease, kafka: producer, store: store, cfg: s.cfg, chain: ch, takeover: true, renewed: acquireStarted}
	var latest *journal.Unit
	var tailCursor journal.Cursor
	var matched *journal.TailMatch
	var anchor *standbyTakeoverProof
	var evidence journal.RecoveryEvidence
	fullyExpired := false
	if pending == nil {
		latest, tailCursor, anchor = session.standbyTail(kctx)
		if anchor != nil {
			evidence = anchor.evidence
		}
	}
	if latest == nil {
		var sequence uint64
		if pending != nil {
			sequence = pending.Snapshot.Reference.JournalSeq
		}
		recovery, err := producer.ReadRecoveryTail(kctx, sequence)
		if err != nil {
			return nil, err
		}
		latest, tailCursor, matched, fullyExpired = recovery.Latest, recovery.Cursor, recovery.Prepared, recovery.FullyExpired
		evidence = recovery.Evidence
	}
	local := session.store.DurableRef()
	if local.JournalSeq != 0 {
		if _, e = pg.CheckJournalAssignment(kctx, lease, local); e != nil {
			return nil, e
		}
	}
	var tail domain.SnapshotRef
	var floorKind string
	if latest != nil {
		tail = latest.Snapshot.Reference
		if _, e = pg.CheckJournalAssignment(kctx, lease, tail); e != nil {
			return nil, e
		}
		floorKind = latest.Kind
	}
	coldExpired := lease.JournalSeq != 0 && local.JournalSeq == 0 && latest == nil && fullyExpired && pending == nil
	if !coldExpired {
		session.floor, e = selectCommittedRecoveryFloor(lease.JournalSeq, local, tail, fullyExpired, pending != nil)
		if e != nil {
			return nil, e
		}
	}
	if e = pg.BindJournalTopic(kctx, lease, producer.Topic, producer.TopicID(),
		canEstablishJournalBinding(lease.JournalSeq, local, tail, fullyExpired, pending != nil)); e != nil {
		return nil, e
	}
	if coldExpired {
		floor, err := pg.ReadJournalRecoveryFloor(kctx, lease, producer.Topic, producer.TopicID())
		if err != nil {
			return nil, err
		}
		if floor.HistoryGapArchive != nil {
			return nil, errors.New("JOURNAL_RECOVERY_HISTORY_ARCHIVE_UNAVAILABLE")
		}
		// One broker transaction marker may follow the application COMMIT.
		// Extra physical offsets make the projected floor insufficient.
		end := floor.NextOffset + 1
		if tailCursor.Offset != end {
			return nil, errors.New("KAFKA_RECOVERY_EMPTY_BOUNDARY_MISMATCH")
		}
		if err := producer.VerifyEmptyRetainedBoundary(kctx, end); err != nil {
			return nil, err
		}
		if err := pg.Check(kctx, lease, 0); err != nil {
			return nil, err
		}
		session.floor, session.expiredFloor, floorKind = floor.Reference, &floor, floor.Kind
		s.log.Event("info", "expired_journal_recovery_floor_verified", map[string]any{
			"chain_key": ch.Key, "journal_seq": floor.Reference.JournalSeq, "offset": end,
		})
	}
	if floorKind == "REORG_BEGIN" || floorKind == "ONLINE_SCOPE_REVOKED" {
		session.reorgUnresolved = floorKind
	}
	session.store.SetAuthorityDeadline(acquireStarted.Add(time.Duration(s.cfg.Config.Control.LeaseTTLMS) * time.Millisecond))
	if pending != nil {
		current, err := pg.CheckJournalAssignment(kctx, lease, pending.Snapshot.Reference)
		if err != nil {
			return nil, err
		}
		if current && matched != nil {
			ref := matched.Unit.Snapshot.Reference
			if ref.Block.ChainKey != ch.Key || ref.OwnerService != ch.Owner || ref.OwnerAssignmentVersion != ch.Assignment {
				return nil, errors.New("JOURNAL_OWNER_MISMATCH")
			}
		}
		// A new writer can legitimately reuse an uncommitted sequence. A
		// committed unit from the old writer must match the exact prepare.
		if current && matched != nil && matched.Unit.Snapshot.Reference.WriterEpoch <= pending.Snapshot.Reference.WriterEpoch {
			if e = store.RecoverPrepared(matched.Unit, matched.Cursor); e != nil {
				return nil, e
			}
		} else if e = store.DiscardPrepared(); e != nil {
			return nil, e
		}
	}
	initialized = true
	if latest != nil {
		if evidence.Policy != "" && evidence.Position.Cursor == tailCursor && evidence.TopicID == producer.TopicID() &&
			(latest.Kind == "BLOCK_COMMIT" || latest.Kind == "ONLINE_BASELINE_COMMIT") &&
			standbyOwnsReference(ch, tail) && tail == session.floor && standbyTailCoversFloor(tail, local, lease) {
			session.recovery = &committedBaseline{snapshot: latest.Snapshot, evidence: evidence, standby: anchor != nil}
		}
		fields := map[string]any{"chain_key": ch.Key, "journal_seq": latest.Snapshot.Reference.JournalSeq, "offset": tailCursor.Offset}
		if anchor != nil {
			fields["anchor_offset"], fields["scan_start"] = anchor.anchorOffset, anchor.scanStart
			s.log.Event("info", "standby_takeover_anchor_verified", fields)
		} else {
			s.log.Event("info", "standby_takeover_full_tail", fields)
		}
	}
	return session, nil
}

func canEstablishJournalBinding(committedSeq uint64, local, tail domain.SnapshotRef, fullyExpired, hasPrepare bool) bool {
	if tail.JournalSeq != 0 {
		return local == tail
	}
	return committedSeq == 0 && local.JournalSeq == 0 && !fullyExpired && !hasPrepare
}

// A fully expired tail still permits HEAD_FIRST from a durable local commit
// that matches the control-plane watermark. A retained tail must agree with or
// extend that commit. PostgreSQL can lag Kafka after a crash after commit.
func selectCommittedRecoveryFloor(committedSeq uint64, local, tail domain.SnapshotRef, fullyExpired, hasPrepare bool) (domain.SnapshotRef, error) {
	if tail.JournalSeq == 0 {
		if fullyExpired && hasPrepare {
			return domain.SnapshotRef{}, errors.New("JOURNAL_PENDING_COMMIT_UNPROVEN")
		}
		expectsCommittedHistory := committedSeq != 0
		if local.JournalSeq != committedSeq || fullyExpired != expectsCommittedHistory {
			return domain.SnapshotRef{}, control.ErrCommittedRecoveryFloorMissing
		}
		return local, nil
	}
	if tail.JournalSeq < max(committedSeq, local.JournalSeq) ||
		tail.JournalSeq == local.JournalSeq && tail != local ||
		tail.WriterEpoch < local.WriterEpoch || tail.OnlineGeneration < local.OnlineGeneration || tail.CanonicalEpoch < local.CanonicalEpoch {
		return domain.SnapshotRef{}, errors.New("JOURNAL_COMMITTED_FLOOR_CONFLICT")
	}
	return tail, nil
}

func (w *writerSession) baseline(ctx context.Context, snapshot *domain.Snapshot, fork bool) error {
	floor := w.floor
	local := w.store.DurableRef()
	if local.JournalSeq > floor.JournalSeq {
		floor = local
	}
	if w.chain.Confirmation == "finalized" && floor.JournalSeq != 0 {
		block := snapshot.Reference.Block
		if block.Number < floor.Block.Number {
			return errFinalizedBaselineBehind
		}
		if !fork && block.Number == floor.Block.Number && block != floor.Block {
			return errors.New("FINALIZED_BASELINE_CONFLICT")
		}
	}
	if snapshot.Reference.CanonicalEpoch > floor.CanonicalEpoch {
		floor.CanonicalEpoch = snapshot.Reference.CanonicalEpoch
	}
	if fork {
		floor.CanonicalEpoch++
	}
	if !w.takeover {
		floor.WriterEpoch = 0
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(w.cfg.Config.Control.RenewalMS)*time.Millisecond)
	defer cancel()
	next, e := w.pg.AllocateBaseline(ctx, w.lease, floor)
	if e != nil {
		return e
	}
	w.lease = next
	w.takeover = false
	snapshot.Reference.WriterEpoch = next.WriterEpoch
	snapshot.Reference.OnlineGeneration = next.Generation
	snapshot.Reference.CanonicalEpoch = next.CanonicalEpoch
	snapshot.Reference.JournalSeq = next.JournalSeq + 1
	return nil
}
func (w *writerSession) heartbeat(ctx context.Context) error {
	if time.Since(w.renewed) < time.Duration(w.cfg.Config.Control.RenewalMS)*time.Millisecond {
		return nil
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(w.cfg.Config.Control.RenewalMS)*time.Millisecond)
	defer cancel()
	renewStarted := time.Now()
	next, e := w.pg.Renew(ctx, w.lease, w.cfg.Config.Control.LeaseTTLMS)
	if e != nil {
		return e
	}
	w.lease = next
	w.renewed = renewStarted
	w.store.SetAuthorityDeadline(renewStarted.Add(time.Duration(w.cfg.Config.Control.LeaseTTLMS) * time.Millisecond))
	return nil
}
func (w *writerSession) publish(ctx context.Context, unit journal.Unit) error {
	return w.publishOwner(ctx, unit, nil, nil)
}
func (w *writerSession) publishScope(ctx context.Context, unit journal.Unit, ledger []byte, job string, fence []byte, gate func() error) error {
	return w.publishOwner(ctx, unit, func() error { return w.store.PrepareScope(unit, ledger, job, fence, gate) }, gate)
}
func (w *writerSession) publishScopeCAS(ctx context.Context, unit journal.Unit, ledger []byte, job string, fence []byte, expected string, gate func() error) error {
	return w.publishOwner(ctx, unit, func() error { return w.store.PrepareScopeCAS(unit, ledger, job, fence, expected, gate) }, gate)
}
func (w *writerSession) publishScopeRecordsCAS(ctx context.Context, unit journal.Unit, ledger []byte, job string, fence []byte, expected string, records map[string]json.RawMessage, gate func() error) error {
	return w.publishOwner(ctx, unit, func() error { return w.store.PrepareScopeRecordsCAS(unit, ledger, job, fence, expected, records, gate) }, gate)
}
func (w *writerSession) publishOwnerRecords(ctx context.Context, unit journal.Unit, records map[string]json.RawMessage, gate func() error) error {
	return w.publishOwner(ctx, unit, func() error { return w.store.PrepareOwnerRecords(unit, records, gate) }, gate)
}
func (w *writerSession) publishOwner(ctx context.Context, unit journal.Unit, prepare func() error, gate func() error) error {
	if e := w.heartbeat(ctx); e != nil {
		return e
	}
	if e := w.lease.ValidateCommit(unit.Snapshot.Reference); e != nil {
		return e
	}
	if prepare == nil {
		prepare = func() error { return w.store.PrepareGuard(unit, gate) }
	}
	if e := prepare(); e != nil {
		return e
	}
	ctx, cancel := context.WithTimeout(ctx, time.Duration(w.cfg.Config.Journal.Kafka.TransactionTimeoutMS)*time.Millisecond)
	defer cancel()
	var notice *journal.CheckpointNotice
	if w.checkpointNotices != nil {
		value, _ := w.checkpointNotices.Load(w.chain.Key)
		notice, _ = value.(*journal.CheckpointNotice)
	}
	checkAuthority := func(ctx context.Context) error {
		if err := w.pg.Check(ctx, w.lease, w.cfg.Config.Control.MinCommitMS); err != nil {
			return err
		}
		switch unit.Kind {
		case "ONLINE_BASELINE_COMMIT", "BLOCK_COMMIT", "REORG_COMMIT":
			if err := bootstrap.CheckFresh(unit.Snapshot, uint64(time.Now().UnixMilli()), w.cfg.Config.MaxBaselineAgeMS(w.chain.Key)); err != nil {
				return err
			}
		}
		return ctx.Err()
	}
	// The scope gate and topic metadata round trip can outlive the lease.
	// Recheck authority and snapshot age after both, without repeating the gate.
	cursor, e := w.kafka.PublishWithRecoveryPolicy(ctx, unit, notice, w.policy.forUnit(unit), func(ctx context.Context) error {
		if err := checkAuthority(ctx); err != nil {
			return err
		}
		if gate != nil {
			return gate()
		}
		return nil
	}, checkAuthority)
	if e != nil {
		return e
	}
	if e = w.pg.Check(ctx, w.lease, 0); e != nil {
		return e
	}
	if notice != nil {
		w.checkpointNotices.CompareAndDelete(w.chain.Key, notice)
	}
	snapshot := unit.Snapshot
	floor := control.JournalRecoveryFloor{
		Reference: snapshot.Reference, Kind: unit.Kind, Source: snapshot.Source, HistoryGaps: snapshot.HistoryGaps,
		HistoryGapArchive: snapshot.HistoryGapArchive, TopicID: w.kafka.TopicID(), NextOffset: cursor.Offset,
	}
	if e = w.pg.CommitWithRecoveryFloor(ctx, w.lease, cursor.Topic, floor); e != nil {
		return e
	}
	if e = w.store.ApplyPreparedScope(cursor, gate); e != nil {
		return e
	}
	w.observeOwnerCommit(unit)
	return nil
}
func (w *writerSession) observeOwnerCommit(unit journal.Unit) {
	w.floor = unit.Snapshot.Reference
	// PG.Committed has already accepted this projection and the matching
	// prepared owner batch is applied. Preserve the observed lease deadline;
	// local catalogue gates must not wait for a later periodic PG renewal.
	w.lease.Generation = max(w.lease.Generation, w.floor.OnlineGeneration)
	w.lease.CanonicalEpoch = max(w.lease.CanonicalEpoch, w.floor.CanonicalEpoch)
	w.lease.JournalSeq = max(w.lease.JournalSeq, w.floor.JournalSeq)
	w.reorgUnresolved = ""
	if unit.Kind == "REORG_BEGIN" || unit.Kind == "ONLINE_SCOPE_REVOKED" {
		w.reorgUnresolved = unit.Kind
	}
}
func (w *writerSession) close() {
	w.kafka.Close()
	ctx, cancel := context.WithTimeout(context.Background(), time.Second)
	defer cancel()
	_ = w.pg.Release(ctx, w.lease)
	w.store.Suspend()
}

// Each complete block read gets a fresh, bounded source window. Preserve the
// configured commit reserve so a failed read can publish ONLINE_SCOPE_REVOKED
// while the last admitted bank is still authoritative. A long batch renews
// between reads; no goroutine may race updates to the writer lease.
func readCompleteWithLease(ctx context.Context, reader stateBlockReader, w *writerSession, tag string) (domain.BlockRef, []domain.Pool, domain.FactBlock, error) {
	if w == nil {
		return readCompleteFacts(ctx, reader, tag)
	}
	if e := w.heartbeat(ctx); e != nil {
		return domain.BlockRef{}, nil, domain.FactBlock{}, e
	}
	deadline := w.renewed.Add(time.Duration(w.cfg.Config.Control.LeaseTTLMS-w.cfg.Config.Control.MinCommitMS) * time.Millisecond)
	source, cancel := context.WithDeadline(ctx, deadline)
	block, pools, facts, e := readCompleteFacts(source, reader, tag)
	cancel()
	if e != nil {
		return domain.BlockRef{}, nil, domain.FactBlock{}, e
	}
	if e = w.heartbeat(ctx); e != nil {
		return domain.BlockRef{}, nil, domain.FactBlock{}, e
	}
	return block, pools, facts, nil
}

// A failed complete read may have exhausted its source window. The fork
// diagnostic must use that same window, leaving the reserve for revocation.
// Reanchoring can confirm the fork later under a fresh writer admission.
func readHeaderWithLease(ctx context.Context, reader interface {
	Header(context.Context, string) (domain.BlockRef, error)
}, w *writerSession, tag string) (domain.BlockRef, error) {
	return readReferenceWithLease(ctx, reader.Header, w, tag)
}

func readReferenceWithLease(ctx context.Context, read func(context.Context, string) (domain.BlockRef, error), w *writerSession, target string) (domain.BlockRef, error) {
	if w == nil {
		return read(ctx, target)
	}
	deadline := w.renewed.Add(time.Duration(w.cfg.Config.Control.LeaseTTLMS-w.cfg.Config.Control.MinCommitMS) * time.Millisecond)
	probe, cancel := context.WithDeadline(ctx, deadline)
	defer cancel()
	return read(probe, target)
}

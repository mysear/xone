package service

import (
	"context"
	"errors"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
)

type standbyWorker struct {
	cancel context.CancelFunc
	done   chan struct{}
}

// Called under the chain actor on an unsuccessful lease acquisition. Unlike
// the caller's tick context, the worker context lasts until promotion or stop.
func (s *Service) startStandby(chain config.Chain, actor *chainActor) {
	if actor.standby != nil {
		select {
		case <-actor.standby.done:
		default:
			return
		}
	}
	s.lifecycleMu.Lock()
	if s.closed.Load() || s.activeContext == nil || s.activeContext.Err() != nil {
		s.lifecycleMu.Unlock()
		return
	}
	ctx, cancel := context.WithCancel(s.activeContext)
	worker := &standbyWorker{cancel: cancel, done: make(chan struct{})}
	actor.standby = worker
	s.standbyWG.Add(1)
	s.lifecycleMu.Unlock()

	go func() {
		defer s.standbyWG.Done()
		defer close(worker.done)
		defer cancel()
		s.runStandby(ctx, chain, actor)
	}()
}

// Once a lease is acquired, cancel the read-only worker before opening the
// transactional client. A stuck worker consumes only the existing lease budget.
func (a *chainActor) stopStandby(ctx context.Context) error {
	if a.standby == nil {
		return nil
	}
	a.standby.cancel()
	select {
	case <-a.standby.done:
		a.standby = nil
		return nil
	case <-ctx.Done():
		return errors.New("STANDBY_STOP_TIMEOUT")
	}
}

type standbyMirror struct {
	reader     *journal.Reader
	checkpoint *reducer.StandbyCheckpoint
}

func (m *standbyMirror) close() {
	if m.reader != nil {
		m.reader.Close()
		*m = standbyMirror{}
	}
}

func (s *Service) runStandby(ctx context.Context, chain config.Chain, actor *chainActor) {
	poll := time.NewTicker(time.Duration(s.cfg.Config.Journal.PollMS) * time.Millisecond)
	defer poll.Stop()
	var mirror standbyMirror
	defer mirror.close()
	lastError := ""
	for ctx.Err() == nil {
		read, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
		err := s.advanceStandby(read, chain, actor, &mirror)
		cancel()
		if err != nil {
			mirror.close()
			if ctx.Err() == nil && lastError != err.Error() {
				s.log.Event("warn", "standby_checkpoint_unavailable", map[string]any{"chain_key": chain.Key, "error_code": err.Error()})
				lastError = err.Error()
			}
		} else {
			lastError = ""
		}
		select {
		case <-ctx.Done():
			return
		case <-poll.C:
		}
	}
}

func (s *Service) checkStandbyAuthority(ctx context.Context, chain config.Chain) error {
	return s.control.CheckStandbyAuthority(ctx, chain.Key, chain.Owner, chain.Assignment, s.cfg.Config.Control.InstanceID)
}

func (s *Service) advanceStandby(ctx context.Context, chain config.Chain, actor *chainActor, mirror *standbyMirror) error {
	cfg := s.cfg.Config.Journal
	store := s.stores[chain.Key]
	leaseIdentity := control.Lease{Chain: chain.Key, Owner: chain.Owner, Assignment: chain.Assignment, Holder: s.cfg.Config.Control.InstanceID}
	checkPeer := func() error { return s.checkStandbyAuthority(ctx, chain) }
	if err := checkPeer(); err != nil {
		return err
	}
	apply := func(unit journal.Unit, position journal.UnitPosition, reseed bool) error {
		cursor := position.Cursor
		if !standbyOwnsReference(chain, unit.Snapshot.Reference) || cursor.Topic != cfg.Kafka.Topics[chain.Key] || cursor.Partition != 0 || cursor.Offset <= 0 {
			return errors.New("STANDBY_CHECKPOINT_IDENTITY")
		}
		advanced := true
		if previous := mirror.checkpoint; previous != nil {
			if cursor.Offset <= previous.Cursor.Offset || position.BeginOffset < previous.Cursor.Offset {
				return errors.New("STANDBY_CURSOR_REGRESSION")
			}
			if reseed {
				if err := validateStandbyReseed(previous.Unit, unit); err != nil {
					return err
				}
			} else {
				if err := journal.ValidateTailTransition(previous.Unit, unit); err != nil {
					return err
				}
			}
			advanced = unit.Snapshot.Reference.JournalSeq > previous.Unit.Snapshot.Reference.JournalSeq
		}
		if err := checkPeer(); err != nil {
			return err
		}
		checkpoint := reducer.StandbyCheckpoint{TopicID: mirror.reader.TopicID(), BeginOffset: position.BeginOffset, Unit: unit, Cursor: cursor}
		if err := store.SaveStandbyCheckpoint(ctx, checkpoint, cfg.MaxBytes); err != nil {
			return err
		}
		mirror.checkpoint = &checkpoint
		actor.standbyObserved.Store(true)
		if advanced {
			s.logStandby("standby_checkpoint_applied", checkpoint)
		}
		return nil
	}

	if mirror.reader == nil {
		transport, err := s.cfg.KafkaTLS()
		if err != nil {
			return err
		}
		reader, err := journal.OpenReadOnly(ctx, cfg.Kafka.Brokers, cfg.Kafka.Topics[chain.Key], cfg.MaxBytes, cfg.Kafka.MaxTailRecords, transport)
		if err != nil {
			return err
		}
		mirror.reader = reader
		if err = reader.RequireTopicID(); err != nil {
			return err
		}
		saved, err := store.LoadStandbyCheckpoint(cfg.MaxBytes)
		if err != nil {
			return err
		}
		if saved == nil {
			actor.standbyObserved.Store(true)
		} else {
			if saved.TopicID != reader.TopicID() || saved.Cursor.Topic != cfg.Kafka.Topics[chain.Key] {
				return errors.New("STANDBY_CHECKPOINT_IDENTITY")
			}
			if _, err := s.control.CheckJournalAssignment(ctx, leaseIdentity, saved.Unit.Snapshot.Reference); err != nil {
				return err
			}
		}
		seed, position, matched, err := s.observeStandbyTail(ctx, reader, leaseIdentity, saved)
		if err != nil {
			return err
		}
		if matched && standbyOwnsReference(chain, saved.Unit.Snapshot.Reference) {
			if err = checkPeer(); err != nil {
				return err
			}
			mirror.checkpoint = saved
			if !actor.standbyObserved.Swap(true) {
				s.logStandby("standby_checkpoint_resumed", *saved)
			}
		} else {
			if seed == nil || !standbyOwnsReference(chain, seed.Snapshot.Reference) {
				// A previous assignment is only a lower bound. Wait for the
				// first full current-assignment unit before replacing it.
				mirror.close()
				return nil
			}
			mirror.checkpoint = saved
			return apply(*seed, position, saved != nil)
		}
	}
	return mirror.reader.ConsumePositioned(ctx, mirror.checkpoint.Cursor, func(unit journal.Unit, position journal.UnitPosition) error {
		return apply(unit, position, false)
	})
}

func standbyOwnsReference(chain config.Chain, ref domain.SnapshotRef) bool {
	return ref.Block.ChainKey == chain.Key && ref.OwnerService == chain.Owner && ref.OwnerAssignmentVersion == chain.Assignment
}

func (s *Service) observeStandbyTail(ctx context.Context, reader *journal.Reader, identity control.Lease, saved *reducer.StandbyCheckpoint) (*journal.Unit, journal.UnitPosition, bool, error) {
	var verified bool
	audited := map[uint64]string{}
	latest, position, start, err := reader.ObserveTail(ctx, func(unit *journal.Unit, position journal.UnitPosition) error {
		ref := unit.Snapshot.Reference
		if ref.Block.ChainKey != identity.Chain {
			return errors.New("JOURNAL_OWNER_MISMATCH")
		}
		if audited[ref.OwnerAssignmentVersion] != ref.OwnerService {
			if _, err := s.control.CheckJournalAssignment(ctx, identity, ref); err != nil {
				return err
			}
			audited[ref.OwnerAssignmentVersion] = ref.OwnerService
		}
		if saved == nil || position.Cursor != saved.Cursor {
			return nil
		}
		actual, actualErr := unit.CanonicalHash()
		expected, expectedErr := saved.Unit.CanonicalHash()
		if position.BeginOffset != saved.BeginOffset || actualErr != nil || expectedErr != nil || actual != expected {
			return errors.New("STANDBY_CHECKPOINT_CONFLICT")
		}
		verified = true
		return nil
	})
	if err != nil {
		return nil, journal.UnitPosition{}, false, err
	}
	if saved != nil && !verified && start <= saved.BeginOffset {
		return nil, journal.UnitPosition{}, false, errors.New("STANDBY_CHECKPOINT_CONFLICT")
	}
	return latest, position, verified, nil
}

func validateStandbyReseed(previous, next journal.Unit) error {
	old, ref := previous.Snapshot.Reference, next.Snapshot.Reference
	if ref.JournalSeq <= old.JournalSeq || ref.WriterEpoch < old.WriterEpoch || ref.CanonicalEpoch < old.CanonicalEpoch ||
		ref.OnlineGeneration < old.OnlineGeneration || ref.OwnerAssignmentVersion < old.OwnerAssignmentVersion {
		return errors.New("STANDBY_CHECKPOINT_REGRESSION")
	}
	if ref.JournalSeq-old.JournalSeq == 1 {
		return journal.ValidateTailTransition(previous, next)
	}
	if previous.Kind == "ONLINE_SCOPE_REVOKED" && ref.OnlineGeneration == old.OnlineGeneration {
		return errors.New("STANDBY_CHECKPOINT_REVOKED_GENERATION")
	}
	return nil
}

func (s *Service) logStandby(event string, checkpoint reducer.StandbyCheckpoint) {
	ref := checkpoint.Unit.Snapshot.Reference
	s.log.Event("info", event, map[string]any{"chain_key": ref.Block.ChainKey, "journal_seq": ref.JournalSeq,
		"writer_epoch": ref.WriterEpoch, "offset": checkpoint.Cursor.Offset, "kind": checkpoint.Unit.Kind})
}

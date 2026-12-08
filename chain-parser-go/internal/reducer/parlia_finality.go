package reducer

import (
	"bytes"
	"errors"

	"github.com/cockroachdb/pebble"
)

const maxParliaFinalityStateBytes = 8 << 10

var parliaFinalityStateKey = []byte("parlia/finality-authority-v1")

// ReadParliaFinalityState returns the owner-local signed finality watermark.
// An absent record means this store has never enabled verified rotations.
func (s *Store) ReadParliaFinalityState() ([]byte, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	return s.readParliaFinalityState()
}

func (s *Store) readParliaFinalityState() ([]byte, error) {
	if s.closed || s.failed {
		return nil, ErrOwnerReopenRequired
	}
	raw, closer, err := s.db.Get(parliaFinalityStateKey)
	if errors.Is(err, pebble.ErrNotFound) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer closer.Close()
	if len(raw) == 0 || len(raw) > maxParliaFinalityStateBytes {
		return nil, errors.New("PARLIA_AUTHORITY_STATE")
	}
	return bytes.Clone(raw), nil
}

// WriteParliaFinalityState commits a verified successor before it can be used
// by the online owner. An ambiguous write uses the ordinary owner reopen gate.
func (s *Store) WriteParliaFinalityState(expected, next []byte) error {
	if len(next) == 0 || len(next) > maxParliaFinalityStateBytes {
		return errors.New("PARLIA_AUTHORITY_STATE")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	current, err := s.readParliaFinalityState()
	if err != nil {
		return err
	}
	if !bytes.Equal(current, expected) {
		return errors.New("PARLIA_AUTHORITY_STATE_CHANGED")
	}
	if bytes.Equal(current, next) {
		return nil
	}
	return s.setOwnerValue(parliaFinalityStateKey, next)
}

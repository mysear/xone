package reducer

import (
	"encoding/json"
	"errors"
	"fmt"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

// ErrOwnerUnitMoved indicates that the requested sequence no longer identifies
// the currently authorized snapshot.
var ErrOwnerUnitMoved = errors.New("OWNER_UNIT_NOT_CURRENT")

// CurrentOwnerUnit reconstructs the canonical unit from the current state and
// the exact journal record observed under the same state lock. Callers with
// an owner receipt must also check the reconstructed canonical hash.
func (s *Store) CurrentOwnerUnit(sequence uint64) (journal.Unit, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if sequence == 0 || !s.currentReady() || s.current.Reference.JournalSeq != sequence {
		return journal.Unit{}, ErrOwnerUnitMoved
	}
	raw, closer, err := s.db.Get([]byte(fmt.Sprintf("journal/%020d", sequence)))
	if err != nil {
		return journal.Unit{}, err
	}
	defer closer.Close()
	var record domain.Record
	if json.Unmarshal(raw, &record) != nil || record.Reference != s.current.Reference {
		return journal.Unit{}, errors.New("OWNER_UNIT_JOURNAL_BINDING")
	}
	return journal.Unit{Kind: record.Kind, Snapshot: clone(*s.current), NormalizedFacts: record.NormalizedFacts}, nil
}

package journal

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"

	"github.com/twmb/franz-go/pkg/kgo"
	"xone/chain-parser-go/internal/domain"
)

// CHECKPOINT_AVAILABLE rides on the first BEGIN after publication. It is
// covered by the same transaction and writer fence, without inserting another
// offset into the exact Unit/transaction-marker recovery interval.
const checkpointHeader = "CHECKPOINT_AVAILABLE"

type CheckpointNotice struct {
	Reference      domain.SnapshotRef `json:"reference"`
	NextOffset     int64              `json:"next_offset"`
	ManifestSHA256 string             `json:"manifest_sha256"`
	PayloadSHA256  string             `json:"payload_sha256"`
}

func (n CheckpointNotice) eligible(next domain.SnapshotRef) bool {
	old := n.Reference
	if old.JournalSeq == 0 || old.JournalSeq >= next.JournalSeq || old.Block.ChainKey != next.Block.ChainKey || old.Block.Number > next.Block.Number || n.NextOffset < 1 {
		return false
	}
	old.Block = next.Block
	old.JournalSeq = next.JournalSeq
	if old != next {
		return false
	}
	for _, d := range []string{n.ManifestSHA256, n.PayloadSHA256} {
		if len(d) != 64 || d == strings.Repeat("0", 64) || strings.ToLower(d) != d {
			return false
		}
		if _, err := hex.DecodeString(d); err != nil {
			return false
		}
	}
	return true
}

func validateCheckpointHeader(record *kgo.Record, frame Frame) error {
	seen := false
	for _, header := range record.Headers {
		if header.Key != checkpointHeader {
			continue
		}
		var notice CheckpointNotice
		if seen || frame.Kind != "BEGIN" || len(header.Value) > 4096 || json.Unmarshal(header.Value, &notice) != nil || !notice.eligible(frame.Reference) || notice.NextOffset > record.Offset {
			return errors.New("CHECKPOINT_DECLARATION_INVALID")
		}
		canonical, err := json.Marshal(notice)
		if err != nil || !bytes.Equal(canonical, header.Value) {
			return errors.New("CHECKPOINT_DECLARATION_INVALID")
		}
		seen = true
	}
	return nil
}

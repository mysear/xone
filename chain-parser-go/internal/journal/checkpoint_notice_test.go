package journal

import (
	"encoding/json"
	"github.com/twmb/franz-go/pkg/kgo"
	"strings"
	"testing"
)

func TestRecoveryPolicyMustBindExactlyOneCommittedDigest(t *testing.T) {
	digest, policy := strings.Repeat("a", 64), strings.Repeat("b", 64)
	record := &kgo.Record{}
	if recoveryPolicy(record, digest) != "" {
		t.Fatal("legacy unit carried policy")
	}
	header := kgo.RecordHeader{Key: recoveryHeader, Value: []byte(digest + policy)}
	record.Headers = []kgo.RecordHeader{header}
	if recoveryPolicy(record, digest) != policy || recoveryPolicy(record, policy) != "" {
		t.Fatal("wrong unit binding")
	}
	record.Headers = append(record.Headers, header)
	if recoveryPolicy(record, digest) != "" {
		t.Fatal("duplicate policy accepted")
	}
}

func TestNoticeRequiresSameEraAndEarlierOffset(t *testing.T) {
	old := fixture(t).Reference
	next := old
	next.JournalSeq++
	n := CheckpointNotice{old, 9, strings.Repeat("a", 64), strings.Repeat("b", 64)}
	raw, e := json.Marshal(n)
	if e != nil {
		t.Fatal(e)
	}
	f := Frame{Kind: "BEGIN", Reference: next}
	r := &kgo.Record{Offset: 10, Headers: []kgo.RecordHeader{{Key: checkpointHeader, Value: raw}}}
	if err := validateCheckpointHeader(r, f); err != nil {
		t.Fatal(err)
	}
	r.Offset = 8
	if validateCheckpointHeader(r, f) == nil {
		t.Fatal("future checkpoint accepted")
	}
	r.Offset = 10
	f.Reference.WriterEpoch++
	if validateCheckpointHeader(r, f) == nil {
		t.Fatal("prior writer accepted")
	}
	f.Reference = next
	r.Headers = append(r.Headers, r.Headers[0])
	if validateCheckpointHeader(r, f) == nil {
		t.Fatal("duplicate notice accepted")
	}
}

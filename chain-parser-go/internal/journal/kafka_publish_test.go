package journal

import "testing"

func TestPrepareKafkaRecordsEncodeFailureIsBeforeTransaction(t *testing.T) {
	frames := []Frame{{
		SchemaVersion: 1,
		Reference:     Unit{}.Snapshot.Reference,
		PayloadSHA256: "not-hex",
	}}
	_, err := prepareKafkaRecords("test", frames, Unit{}, nil, "")
	if err == nil || err.Error() != "KAFKA_ENCODE" {
		t.Fatalf("prepareKafkaRecords error = %v, want KAFKA_ENCODE", err)
	}
}

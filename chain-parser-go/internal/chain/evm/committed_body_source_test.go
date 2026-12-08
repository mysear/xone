package evm

import (
	"context"
	"encoding/json"
	"testing"
)

func TestVerifyCommittedNativeRPCBodyReplaysActualBodyAndLegacyBor(t *testing.T) {
	for _, name := range []string{"arbitrum", "polygon-synthetic"} {
		t.Run(name, func(t *testing.T) {
			fixture := newNormalNativeFixture(t, name)
			raw := fixture.full[fixture.target.Number]
			wanted := fullBodyCoverage
			if name == "polygon-synthetic" {
				wanted = borBodyCoverage
			}
			ref, err := blockReference(fixture.chain.Key, fixture.target)
			if err != nil {
				t.Fatal(err)
			}
			scope, err := VerifyNativeRPCBodySource(context.Background(), raw, ref)
			if err != nil || scope != wanted {
				t.Fatalf("scope=%q error=%v", scope, err)
			}
			ref.Hash = ref.ParentHash
			if _, err := VerifyNativeRPCBodySource(context.Background(), raw, ref); err == nil || err.Error() != "EVM_BODY_SOURCE_BLOCK_MISMATCH" {
				t.Fatalf("expected wrong reference to fail, got %v", err)
			}
		})
	}
}

func TestVerifyCommittedNativeRPCBodyRejectsOfflineRawFallback(t *testing.T) {
	fixture := newNormalNativeFixture(t, "polygon-synthetic")
	raw := fixture.full[fixture.target.Number]
	ref, err := blockReference(fixture.chain.Key, fixture.target)
	if err != nil {
		t.Fatal(err)
	}
	var body map[string]json.RawMessage
	var txs []map[string]json.RawMessage
	if json.Unmarshal(raw, &body) != nil || json.Unmarshal(body["transactions"], &txs) != nil || len(txs) < 2 {
		t.Fatal("expected canonical transaction and derived Bor observation")
	}
	txs[0]["type"] = json.RawMessage(`"0x7f"`)
	body["transactions"], err = json.Marshal(txs)
	if err != nil {
		t.Fatal(err)
	}
	raw, err = json.Marshal(body)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := VerifyNativeRPCBodySource(context.Background(), raw, ref); err == nil || err.Error() != "EVM_BODY_SOURCE_RAW_FETCH_REQUIRED" {
		t.Fatalf("expected raw-only fallback to fail offline, got %v", err)
	}
}

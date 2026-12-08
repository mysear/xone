package evm

import (
	"encoding/json"
	"testing"
)

const opProofSupplements = "op-proof-supplements"

func readOPBatchFixture(t *testing.T, name string, evidence *OPBatchEvidence) {
	t.Helper()
	readOriginFixture(t, name, evidence)
	restoreOPTestWithdrawalLists(t, evidence.Descendants)
}

func readOPOriginHeaders(t *testing.T, name string) []json.RawMessage {
	t.Helper()
	var headers []json.RawMessage
	readOriginFixture(t, name, &headers)
	restoreOPTestWithdrawalLists(t, headers)
	return headers
}

// The compact legacy Ethereum headers omitted the list committed by their
// withdrawals root. Join the retained lists by the exact header identity.
func restoreOPTestWithdrawalLists(t *testing.T, headers []json.RawMessage) {
	t.Helper()
	type withdrawalEvidence struct {
		Hash        string          `json:"hash"`
		Number      string          `json:"number"`
		Root        string          `json:"withdrawals_root"`
		Withdrawals json.RawMessage `json:"withdrawals"`
	}
	var supplement struct{ Headers []withdrawalEvidence }
	if err := json.Unmarshal(readChainReceiptArtifact(t, opProofSupplements, "ethereum-l1-withdrawals.json"), &supplement); err != nil {
		t.Fatal(err)
	}
	byHash := make(map[string]withdrawalEvidence, len(supplement.Headers))
	for _, entry := range supplement.Headers {
		if _, exists := byHash[entry.Hash]; exists || entry.Hash == "" || len(entry.Withdrawals) == 0 {
			t.Fatal("invalid or duplicate Ethereum withdrawals evidence", entry.Hash)
		}
		byHash[entry.Hash] = entry
	}
	for i, raw := range headers {
		var fields map[string]json.RawMessage
		if err := json.Unmarshal(raw, &fields); err != nil {
			t.Fatal(err)
		}
		if _, present := fields["withdrawals"]; present {
			continue
		}
		var hash, number, root string
		if json.Unmarshal(fields["hash"], &hash) != nil || json.Unmarshal(fields["number"], &number) != nil || json.Unmarshal(fields["withdrawalsRoot"], &root) != nil {
			t.Fatal("Ethereum fixture is missing a withdrawal commitment")
		}
		entry, exists := byHash[hash]
		if !exists || entry.Number != number || entry.Root != root {
			t.Fatal("withdrawals evidence does not belong to the Ethereum fixture", number, hash)
		}
		fields["withdrawals"] = entry.Withdrawals
		restored, err := json.Marshal(fields)
		if err != nil {
			t.Fatal(err)
		}
		if _, err := VerifyChainHeaderJSON(t.Context(), "evm:1", restored); err != nil {
			t.Fatal("restored Ethereum fixture failed header verification", hash, err)
		}
		headers[i] = restored
	}
}

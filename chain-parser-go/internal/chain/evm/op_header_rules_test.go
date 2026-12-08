package evm

import (
	"context"
	"encoding/json"
	"math/big"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/params"
)

func TestOPFeeExtraDataForkBoundaries(t *testing.T) {
	holocene := []byte{0, 0, 0, 0, 250, 0, 0, 0, 6}
	jovian := append([]byte{1}, holocene[1:]...)
	jovian = append(jovian, make([]byte, 8)...)
	zeroElasticity := append([]byte(nil), jovian...)
	zeroElasticity[8] = 0
	for _, tc := range []struct {
		time  uint64
		extra []byte
		valid bool
	}{
		{opHoloceneTime - 1, nil, true},
		{opHoloceneTime - 1, holocene, false},
		{opHoloceneTime, nil, false},
		{opHoloceneTime, holocene, true},
		{opJovianTime - 1, jovian, false},
		{opJovianTime, holocene, false},
		{opJovianTime, jovian, true},
		{opJovianTime, zeroElasticity, false},
	} {
		if err := verifyOPFeeExtraData(tc.time, tc.extra); (err == nil) != tc.valid {
			t.Errorf("timestamp %d, extraData %x: expected valid=%v, got %v", tc.time, tc.extra, tc.valid, err)
		}
	}
}

func TestBaseDenimHeaderAndParentFee(t *testing.T) {
	const height = uint64(63467851)
	const timestamp = uint64(1795883945)
	zero := uint64(0)
	beacon := common.Hash{1}
	buildHeader := func(number, seconds uint64) *types.Header {
		return &types.Header{
			Number: new(big.Int).SetUint64(number), Time: seconds, Difficulty: big.NewInt(0),
			UncleHash: types.EmptyUncleHash, GasLimit: 6_000, GasUsed: 1_000, BaseFee: big.NewInt(100),
			Extra:       []byte{1, 0, 0, 0, 250, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0, 0},
			BlobGasUsed: &zero, ExcessBlobGas: &zero, ParentBeaconRoot: &beacon,
		}
	}
	parent := buildHeader(height-1, timestamp)
	child := buildHeader(height, timestamp)
	child.ParentHash = parent.Hash()
	for _, header := range []*types.Header{parent, child, buildHeader(height+1, timestamp+1),
		buildHeader(baseDenimActivationBlock-1, 1793901599), buildHeader(baseDenimActivationBlock, 1793901601)} {
		if err := verifyOPHeaderRules("evm:8453", header); err != nil {
			t.Fatalf("scheduled Base header %d rejected: %v", header.Number, err)
		}
	}
	if err := verifyOPParentBaseFee("evm:8453", parent, child); err != nil {
		t.Fatal("Base Denim same-second parent rejected", err)
	}
	if err := verifyOPParentBaseFee("evm:10", parent, child); err == nil || err.Error() != "OP_HEADER_FEE_PARENT_IDENTITY" {
		t.Fatal("OP Mainnet same-second parent accepted", err)
	}
	for _, header := range []*types.Header{buildHeader(height, timestamp-1), buildHeader(height+1, timestamp),
		buildHeader(baseDenimActivationBlock-1, 1793901600)} {
		if err := verifyOPHeaderRules("evm:8453", header); err == nil || err.Error() != "BASE_DENIM_HEADER_TIMESTAMP" {
			t.Fatalf("invalid Base timestamp for %d accepted: %v", header.Number, err)
		}
	}
	child.BaseFee.SetUint64(101)
	if err := verifyOPParentBaseFee("evm:8453", parent, child); err == nil || err.Error() != "OP_HEADER_BASE_FEE_MISMATCH" {
		t.Fatal("invalid parent-derived Base fee accepted", err)
	}
}

// Rehash each changed header and update transaction positions without changing
// their signed bytes or trie root. These are semantically invalid OP payloads,
// not corrupt hashes that would already fail the generic commitment check.
func opBlockWithHeaderMutation(t *testing.T, original json.RawMessage, change func(*types.Header)) json.RawMessage {
	t.Helper()
	var fields map[string]json.RawMessage
	var header types.Header
	if err := json.Unmarshal(original, &fields); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(original, &header); err != nil {
		t.Fatal(err)
	}
	change(&header)
	encoded, err := json.Marshal(&header)
	if err != nil {
		t.Fatal(err)
	}
	var updated map[string]json.RawMessage
	if err = json.Unmarshal(encoded, &updated); err != nil {
		t.Fatal(err)
	}
	for name, value := range updated {
		fields[name] = value
	}
	blockHash, _ := json.Marshal(header.Hash().Hex())
	fields["hash"] = blockHash
	var transactions []map[string]json.RawMessage
	if err = json.Unmarshal(fields["transactions"], &transactions); err != nil {
		t.Fatal(err)
	}
	for _, transaction := range transactions {
		transaction["blockHash"] = blockHash
	}
	fields["transactions"], err = json.Marshal(transactions)
	if err != nil {
		t.Fatal(err)
	}
	changed, err := json.Marshal(fields)
	if err != nil {
		t.Fatal(err)
	}
	return changed
}

func TestOPMainnetFixedHeaderRules(t *testing.T) {
	ctx := context.Background()
	for _, fixture := range []string{
		"op-mainnet-withdrawals/origin-144644465.json.gz",
		"op-mainnet-batches/portal-origin-26454436.json.gz",
	} {
		t.Run(fixture, func(t *testing.T) {
			var evidence OPOriginEvidence
			readOriginFixture(t, fixture, &evidence)
			body, err := VerifyChainBlockJSON(ctx, "evm:10", evidence.Block, 32<<20)
			if err != nil {
				t.Fatal("original mainnet block rejected", err)
			}
			semantics, err := ResolveNativeSemantics("evm:10", body.HeaderCommitment)
			if err != nil || !semantics.Admitted {
				t.Fatal("original mainnet native rules unavailable", semantics, err)
			}
			for _, fault := range []struct {
				name, want string
				change     func(*types.Header)
			}{
				{"difficulty", "OP_HEADER_DIFFICULTY", func(h *types.Header) { h.Difficulty = big.NewInt(1) }},
				{"nonce", "OP_HEADER_NONCE", func(h *types.Header) { h.Nonce = types.EncodeNonce(1) }},
				{"uncles", "OP_HEADER_UNCLE_HASH", func(h *types.Header) { h.UncleHash = common.HexToHash("0x1") }},
				{"gas limit", "OP_HEADER_GAS_LIMIT", func(h *types.Header) { h.GasLimit = params.MaxGasLimit + 1 }},
				{"gas used", "OP_HEADER_GAS_USED", func(h *types.Header) { h.GasUsed = h.GasLimit + 1 }},
			} {
				t.Run(fault.name, func(t *testing.T) {
					changed := opBlockWithHeaderMutation(t, evidence.Block, fault.change)
					var fields map[string]json.RawMessage
					var transactions struct{ Transactions []struct{ Hash string } }
					if err := json.Unmarshal(changed, &fields); err != nil {
						t.Fatal(err)
					}
					if err := json.Unmarshal(changed, &transactions); err != nil {
						t.Fatal(err)
					}
					var hashes []string
					for _, transaction := range transactions.Transactions {
						hashes = append(hashes, transaction.Hash)
					}
					fields["transactions"], _ = json.Marshal(hashes)
					headerOnly, err := json.Marshal(fields)
					if err != nil {
						t.Fatal(err)
					}
					// Check only the shared RLP serializer/hash here, without granting
					// another chain's provenance to this OP payload.
					if _, err := VerifyChainHeaderJSON(ctx, "evm:1", headerOnly); err != nil {
						t.Fatal("rehashing control failed", err)
					}
					if _, err := VerifyChainBlockJSON(ctx, "evm:10", changed, 32<<20); err == nil || err.Error() != fault.want {
						t.Fatal("invalid OP fixed header accepted", err)
					}
				})
			}
		})
	}
}

func TestOPMainnetFixedHeaderBedrockBoundary(t *testing.T) {
	ctx := context.Background()
	for _, tc := range []struct {
		name      string
		height    uint64
		timestamp uint64
		admitted  bool
	}{
		{"legacy genesis", 0, 0, false},
		{"pre Bedrock", opBedrockHeight - 1, opBedrockTime - 1, false},
		{"migrated genesis", opBedrockHeight, opBedrockTime, true},
		{"post Bedrock", opBedrockHeight + 1, opBedrockTime + opBlockSeconds, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// This synthetic boundary header does not claim actual chain inclusion.
			header := &types.Header{Number: new(big.Int).SetUint64(tc.height), Time: tc.timestamp, Difficulty: big.NewInt(0), UncleHash: types.EmptyUncleHash, GasLimit: params.MaxGasLimit, GasUsed: params.MaxGasLimit}
			raw, err := json.Marshal(header)
			if err != nil {
				t.Fatal(err)
			}
			verified, err := VerifyChainHeaderJSON(ctx, "evm:10", raw)
			if err != nil {
				t.Fatal("maximum valid gas boundary rejected", err)
			}
			semantics, err := ResolveNativeSemantics("evm:10", verified)
			if err != nil || semantics.Admitted != tc.admitted {
				t.Fatal("native semantics admission changed", semantics, err)
			}
			header.Difficulty = big.NewInt(1)
			header.Nonce = types.EncodeNonce(1)
			header.UncleHash = common.HexToHash("0x1")
			header.GasLimit = params.MaxGasLimit + 1
			header.GasUsed = header.GasLimit + 1
			raw, err = json.Marshal(header)
			if err != nil {
				t.Fatal(err)
			}
			_, err = VerifyChainHeaderJSON(ctx, "evm:10", raw)
			if !tc.admitted {
				if err != nil {
					t.Fatal("legacy header handling changed", err)
				}
			} else if err == nil || err.Error() != "OP_HEADER_DIFFICULTY" {
				t.Fatal("Bedrock rules not enforced at activation", err)
			}
		})
	}
}

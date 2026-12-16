package evm

import (
	"context"
	"encoding/json"
	"errors"
	"math/big"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/params"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// An empty, locally hashed body also lets ReadComplete exercise receipts, both
// numerical body witnesses and the closing anchor after a moving-tag selection.
func addHeadTestBlock(t *testing.T, f *normalNativeFixture, number int64, parent common.Hash, stamp int64) (string, common.Hash) {
	t.Helper()
	if number > 1 && parent == common.HexToHash(f.chain.Genesis) {
		// Competing heads share one verified parent for the pinned fee read.
		_, parent = addHeadTestHeader(t, f, number-1, parent, int64(*params.MainnetChainConfig.PragueTime))
	}
	return addHeadTestHeader(t, f, number, parent, stamp)
}

func addHeadTestHeader(t *testing.T, f *normalNativeFixture, number int64, parent common.Hash, stamp int64) (string, common.Hash) {
	t.Helper()
	h := &types.Header{Number: big.NewInt(number), ParentHash: parent, UncleHash: types.EmptyUncleHash, Root: types.EmptyRootHash,
		TxHash: types.EmptyTxsHash, ReceiptHash: types.EmptyReceiptsHash, Difficulty: big.NewInt(0), GasLimit: 30000000,
		Time: uint64(stamp), BaseFee: big.NewInt(1), Extra: []byte{}}
	mainnet := params.MainnetChainConfig
	if mainnet.IsShanghai(h.Number, h.Time) {
		h.WithdrawalsHash = &types.EmptyWithdrawalsHash
	}
	if mainnet.IsCancun(h.Number, h.Time) {
		var blobGasUsed, excessBlobGas uint64
		var beaconRoot common.Hash
		h.BlobGasUsed, h.ExcessBlobGas, h.ParentBeaconRoot = &blobGasUsed, &excessBlobGas, &beaconRoot
	}
	if mainnet.IsPrague(h.Number, h.Time) {
		h.RequestsHash = &types.EmptyRequestsHash
	}
	raw, err := json.Marshal(h)
	if err != nil {
		t.Fatal(err)
	}
	var fields map[string]json.RawMessage
	if err = json.Unmarshal(raw, &fields); err != nil {
		t.Fatal(err)
	}
	fields["transactions"] = json.RawMessage("[]")
	if h.WithdrawalsHash != nil {
		fields["withdrawals"] = json.RawMessage("[]")
	}
	raw, err = json.Marshal(fields)
	if err != nil {
		t.Fatal(err)
	}
	key := "0x" + h.Number.Text(16)
	f.headers[key], f.full[key], f.receipts[h.Hash().Hex()] = raw, raw, []Receipt{}
	return key, h.Hash()
}

func headTestReference(t *testing.T, fixture *normalNativeFixture, tag string) domain.BlockRef {
	t.Helper()
	var block RawBlock
	if err := json.Unmarshal(fixture.headers[tag], &block); err != nil {
		t.Fatal(err)
	}
	reference, err := blockReference(fixture.chain.Key, block)
	if err != nil {
		t.Fatal(err)
	}
	return reference
}

func newNativeHeadEndpoint() *normalNativeFixture {
	genesis, _ := knownBodyGenesis("evm:1")
	return &normalNativeFixture{chain: config.Chain{Key: "evm:1", Genesis: genesis,
		BlockIntegrity: ChainNativeCommitmentsV2, ReceiptsMode: "bulk-auto",
		NativeProof: &config.NativeProofConfig{MaxBytes: 16 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}},
		headers: map[string]json.RawMessage{}, full: map[string]json.RawMessage{}, receipts: map[string][]Receipt{}}
}

func TestNativeTailHeaderByHashRequiresTheRequestedVerifiedHeader(t *testing.T) {
	fixture := newNativeHeadEndpoint()
	parent := common.HexToHash(fixture.chain.Genesis)
	stamp := time.Now().Unix() - 2
	tag, hash := addHeadTestBlock(t, fixture, 25000001, parent, stamp)
	header := fixture.headers[tag]
	otherTag, _ := addHeadTestBlock(t, fixture, 25000002, hash, stamp+1)
	var corrupt map[string]json.RawMessage
	if err := json.Unmarshal(header, &corrupt); err != nil {
		t.Fatal(err)
	}
	corrupt["gasUsed"] = json.RawMessage(`"0x1"`)
	invalid, err := json.Marshal(corrupt)
	if err != nil {
		t.Fatal(err)
	}
	want := headTestReference(t, fixture, tag)
	for _, test := range []struct {
		name   string
		header json.RawMessage
		valid  bool
	}{
		{"matching", header, true},
		{"different-header", fixture.headers[otherTag], false},
		{"invalid-commitment", invalid, false},
	} {
		t.Run(test.name, func(t *testing.T) {
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				var req struct {
					Method string
					Params []json.RawMessage
				}
				if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
					t.Error(err)
					return
				}
				if req.Method != "eth_getBlockByHash" || len(req.Params) != 2 ||
					string(req.Params[0]) != `"`+want.Hash+`"` || string(req.Params[1]) != "false" {
					t.Errorf("unqualified request: %+v", req)
					return
				}
				if err := json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1, "result": test.header}); err != nil {
					t.Error(err)
				}
			}))
			defer server.Close()
			adapter := &Adapter{Client: rpc.New([]string{server.URL}, time.Second, 1<<20), Chain: fixture.chain}
			got, err := (TailHeaderReader{Adapter: adapter}).HeaderByHash(t.Context(), want.Hash)
			if test.valid && (err != nil || got != want) || !test.valid && err == nil {
				t.Fatalf("header = %+v, err = %v", got, err)
			}
		})
	}
}

func TestPinnedTailReadSkipsAnotherBranchAndRequiresTwoReceiptWitnesses(t *testing.T) {
	for _, tc := range []struct {
		name    string
		matches int
	}{
		{"two-eligible-witnesses", 2},
		{"one-eligible-witness", 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			wrong := newNativeHeadEndpoint()
			parent := common.HexToHash(wrong.chain.Genesis)
			stamp := time.Now().Unix() - 2
			tag, wrongHash := addHeadTestBlock(t, wrong, 25000001, parent, stamp-1)
			urls := []string{wrong.serve(t).URL}
			var expected domain.BlockRef
			var witnesses []*normalNativeFixture
			for range tc.matches {
				peer := newNativeHeadEndpoint()
				peerTag, _ := addHeadTestBlock(t, peer, 25000001, parent, stamp)
				expected = headTestReference(t, peer, peerTag)
				urls = append(urls, peer.serve(t).URL)
				witnesses = append(witnesses, peer)
			}
			adapter := &Adapter{Client: rpc.New(urls, 5*time.Second, 16<<20), Chain: wrong.chain}
			reader := TailHeaderReader{Adapter: adapter}
			if ref, err := reader.Header(t.Context(), tag); err != nil || ref.Hash != wrongHash.Hex() {
				t.Fatalf("unqualified read did not observe initial branch: %+v, %v", ref, err)
			}
			ctx := WithPinnedBlockReference(t.Context(), expected)
			if ref, err := reader.Header(ctx, tag); err != nil || ref != expected {
				t.Fatalf("pinned ancestor: %+v, %v", ref, err)
			}
			ref, _, facts, err := adapter.ReadCompleteFacts(ctx, tag)
			if tc.matches == 2 {
				if err != nil || ref != expected || facts.Block != expected {
					t.Fatalf("pinned complete block: %+v, %+v, %v", ref, facts.Block, err)
				}
			} else if err == nil || err.Error() != "RECEIPT_WITNESS_SOURCE_REQUIRED" {
				t.Fatalf("a single matching witness was accepted: %+v, %v", ref, err)
			}
			if wrong.fullReads.Load() == 0 || wrong.receiptReads.Load() != 0 {
				t.Fatalf("wrong branch reads full=%d receipts=%d", wrong.fullReads.Load(), wrong.receiptReads.Load())
			}
			for _, witness := range witnesses {
				if witness.receiptReads.Load() == 0 {
					t.Fatal("matching provider did not supply receipts")
				}
			}
		})
	}
}

func TestCommittedReceiptRecoveryPinsTheJournalBlockBeforeProviderSelection(t *testing.T) {
	wrong := newNativeHeadEndpoint()
	first := newNativeHeadEndpoint()
	second := newNativeHeadEndpoint()
	parent := common.HexToHash(first.chain.Genesis)
	stamp := time.Now().Unix() - 2
	addHeadTestBlock(t, wrong, 25000001, parent, stamp-1)
	tag, _ := addHeadTestBlock(t, first, 25000001, parent, stamp)
	addHeadTestBlock(t, second, 25000001, parent, stamp)
	expected := headTestReference(t, first, tag)
	adapter := &Adapter{
		Client: rpc.New([]string{wrong.serve(t).URL, first.serve(t).URL, second.serve(t).URL}, 5*time.Second, 16<<20),
		Chain:  first.chain,
	}
	block, receipts, err := adapter.ReadCommittedReceipts(t.Context(), expected, 16)
	if err != nil || block.Hash != expected.Hash || block.NativeCoverage == nil || len(receipts) != 0 {
		t.Fatalf("committed block was not recovered: hash=%s, receipts=%d, err=%v", block.Hash, len(receipts), err)
	}
	if wrong.fullReads.Load() == 0 || wrong.receiptReads.Load() != 0 ||
		first.receiptReads.Load() == 0 || second.receiptReads.Load() == 0 {
		t.Fatal("receipt witnesses were not selected from the committed branch")
	}
}

func TestCachedBodyRejectsAnAlternateBranchBeforeReadingReceipts(t *testing.T) {
	opening := newNativeHeadEndpoint()
	alternate := newNativeHeadEndpoint()
	parent := common.HexToHash(opening.chain.Genesis)
	stamp := time.Now().Unix() - 2
	tag, _ := addHeadTestBlock(t, opening, 25000001, parent, stamp)
	addHeadTestBlock(t, alternate, 25000001, parent, stamp-1)
	limits, err := NativeRuntimeLimits(opening.chain)
	if err != nil {
		t.Fatal(err)
	}
	reader := &Adapter{Client: rpc.New([]string{opening.serve(t).URL}, 5*time.Second, 16<<20), Chain: opening.chain}
	proof, err := reader.ReadNativeBlockProof(t.Context(), tag, limits)
	if err != nil {
		t.Fatal(err)
	}
	reader.Client = rpc.New([]string{alternate.serve(t).URL}, 5*time.Second, 16<<20)
	_, err = reader.readNativeReceiptCoverageCached(t.Context(), proof.Block, "bulk-auto", limits, &proof)
	if err == nil || err.Error() != "NATIVE_PROOF_TARGET_IDENTITY" || alternate.receiptReads.Load() != 0 {
		t.Fatalf("alternate fork reached receipt reads: err=%v, reads=%d", err, alternate.receiptReads.Load())
	}
}

func TestAvalancheFinalizedHeaderReadsSettledReferenceWithoutBody(t *testing.T) {
	f := newNormalNativeFixture(t, "avalanche-current")
	f.full = nil
	a := &Adapter{Client: rpc.New([]string{f.serve(t).URL}, 5*time.Second, 16<<20), Chain: f.chain}
	expected, err := blockReference(f.chain.Key, f.target)
	if err != nil {
		t.Fatal(err)
	}
	got, err := a.Header(context.Background(), "finalized")
	if err != nil || got != expected || f.tagReads.Load() != 1 || f.fullReads.Load() != 0 {
		t.Fatalf("finalized reference = %+v (%v), want %+v, tag reads = %d, body reads = %d",
			got, err, expected, f.tagReads.Load(), f.fullReads.Load())
	}
}

func updateRetainedCorethHeader(t *testing.T, headerJSON json.RawMessage, field string, value any) json.RawMessage {
	t.Helper()
	var fields map[string]json.RawMessage
	if err := json.Unmarshal(headerJSON, &fields); err != nil {
		t.Fatal(err)
	}
	encodedValue, err := json.Marshal(value)
	if err != nil {
		t.Fatal(err)
	}
	fields[field] = encodedValue
	raw, err := json.Marshal(fields)
	if err != nil {
		t.Fatal(err)
	}
	var header types.Header
	if err = json.Unmarshal(raw, &header); err != nil {
		t.Fatal(err)
	}
	encoded, err := encodeCorethHeader(&header, fields)
	if err != nil {
		t.Fatal(err)
	}
	fields["hash"], _ = json.Marshal(crypto.Keccak256Hash(encoded))
	raw, err = json.Marshal(fields)
	if err != nil {
		t.Fatal(err)
	}
	return raw
}

func TestAvalanchePinnedSuccessorSkipsAnotherSettlementBranch(t *testing.T) {
	canonical := newNormalNativeFixture(t, "avalanche-current")
	canonicalURL := canonical.serve(t).URL
	observer := &Adapter{Client: rpc.New([]string{canonicalURL}, 5*time.Second, 16<<20), Chain: canonical.chain}
	view, err := observer.ReadAvalancheFinalizedView(t.Context())
	if err != nil || len(view.Successors) == 0 || view.Successors[len(view.Successors)-1].ParentHash != view.Settled.Hash {
		t.Fatalf("unlinked settlement view: %+v, %v", view, err)
	}
	for _, tc := range []struct {
		name         string
		secondSource bool
	}{
		{name: "two-eligible-witnesses", secondSource: true},
		{name: "one-eligible-witness"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ctx := t.Context()
			for _, successor := range view.Successors {
				ctx = WithPinnedBlockReference(ctx, successor)
			}
			other := newNormalNativeFixture(t, "avalanche-current")
			other.headers[other.observed] = updateRetainedCorethHeader(t, other.headers[other.observed], "mixHash", common.Hash{1})
			urls := []string{other.serve(t).URL, canonicalURL}
			if tc.secondSource {
				peer := newNormalNativeFixture(t, "avalanche-current")
				urls = append(urls, peer.serve(t).URL)
			}
			a := &Adapter{Client: rpc.New(urls, 5*time.Second, 16<<20), Chain: canonical.chain}
			ref, _, facts, err := a.ReadSettlement(ctx, view.Settled.Number, view.Settled)
			if tc.secondSource {
				if err != nil || ref != view.Settled || facts == nil || len(facts.Blocks) != 1 || facts.Blocks[0].Block != view.Settled {
					t.Fatalf("pinned settlement block: %+v, %v", ref, err)
				}
			} else if err == nil || err.Error() != "RECEIPT_WITNESS_SOURCE_REQUIRED" {
				t.Fatalf("expected two eligible witnesses: %+v, %v", ref, err)
			}
			if other.fullReads.Load() == 0 || other.receiptReads.Load() != 0 {
				t.Fatalf("other branch reads full=%d receipts=%d", other.fullReads.Load(), other.receiptReads.Load())
			}
		})
	}
}

func TestNativeSettledHeadRejectsDisconnectedExecution(t *testing.T) {
	f := newNormalNativeFixture(t, "avalanche-current")
	f.headers[f.observed] = updateRetainedCorethHeader(t, f.headers[f.observed], "parentHash", common.Hash{1})
	a := &Adapter{Client: rpc.New([]string{f.serve(t).URL}, 5*time.Second, 16<<20), Chain: f.chain}
	_, err := a.ReadNativeSettledBlockProof(context.Background(), "latest", nativeProofTestLimits())
	if err == nil || err.Error() != "NATIVE_HEAD_SETTLEMENT_ANCESTRY" {
		t.Fatalf("expected disconnected settlement rejection, got %v", err)
	}
	if _, err = a.Header(context.Background(), "finalized"); err == nil || err.Error() != "NATIVE_HEAD_SETTLEMENT_ANCESTRY" {
		t.Fatalf("expected disconnected finalized reference rejection, got %v", err)
	}
	if f.fullReads.Load() != 0 {
		t.Fatal("read execution body before verifying its ancestry")
	}
}

func TestAvalancheMovingHeadKeepsSettlementBranchAfterBodyRead(t *testing.T) {
	primary := newNormalNativeFixture(t, "avalanche-current")
	backup := newNormalNativeFixture(t, "avalanche-current")
	witness := newNormalNativeFixture(t, "avalanche-current")
	urls := []string{primary.serve(t).URL, backup.serve(t).URL, witness.serve(t).URL}
	a := &Adapter{Client: rpc.New(urls, 5*time.Second, 16<<20), Chain: primary.chain}
	ctx := t.Context()
	block, err := a.Block(ctx, "finalized")
	if err != nil || primary.tagReads.Load() != 1 {
		t.Fatalf("primary moving head: %v, tag reads=%d", err, primary.tagReads.Load())
	}
	// The settled execution block remains the same while the provider changes
	// its settling tip after opening the body session.
	other := updateRetainedCorethHeader(t, primary.headers[primary.observed], "mixHash", common.Hash{1})
	primary.observedOverride.Store(&other)
	block, _, err = a.ReadQualifiedReceipts(ctx, block, true)
	if err != nil {
		t.Fatal(err)
	}
	if err = a.RecheckQualifiedBlock(ctx, block); err != nil {
		t.Fatal(err)
	}
	if primary.receiptReads.Load() != 0 || backup.receiptReads.Load() == 0 || witness.receiptReads.Load() == 0 {
		t.Fatalf("receipt reads primary=%d backup=%d witness=%d", primary.receiptReads.Load(), backup.receiptReads.Load(), witness.receiptReads.Load())
	}
}

func TestOnlineNativeHeadSelection(t *testing.T) {
	for _, tc := range []struct {
		scenario string
		wantErr  string
		peerTags int32
	}{
		{"healthy", "", 0},
		{"stale-primary", "", 1},
		{"safe-tag", "", 1},
		{"latest-tag", "", 1},
		{"record-failed", "RPC_RECORDING_FAILED", 1},
		{"canceled", "context canceled", 1},
		{"byte-limit", "RECEIPT_PROOF_BUDGET", 1},
		{"exact-history", "", 0},
		{"both-stale", "BASELINE_TOO_OLD", 1},
		{"only-duplicate", "BASELINE_TOO_OLD", 0},
		{"wrong-genesis", "BLOCK_BODY_FINGERPRINT", 0},
		{"future-primary", "BASELINE_FUTURE_TIMESTAMP", 0},
		{"future-peer", "BASELINE_FUTURE_TIMESTAMP", 1},
		{"invalid-hash", "BLOCK_INTEGRITY_HEADER_HASH", 1},
		{"same-height-fork", "NATIVE_HEAD_PROVIDER_DISAGREEMENT", 1},
		{"peer-rewrote-old", "NATIVE_HEAD_PROVIDER_DISAGREEMENT", 1},
		{"primary-rewrote-fresh", "NATIVE_HEAD_PROVIDER_DISAGREEMENT", 1},
		{"header-limit", "NATIVE_HEAD_HEADER_BUDGET", 1},
	} {
		t.Run(tc.scenario, func(t *testing.T) {
			first, peer := newNativeHeadEndpoint(), newNativeHeadEndpoint()
			now := time.Now().Unix()
			parent := common.HexToHash(first.chain.Genesis)
			old, oldHash := addHeadTestBlock(t, first, 25000001, parent, now-180)
			fresh, freshHash := addHeadTestBlock(t, first, 25000002, oldHash, now-2)
			addHeadTestBlock(t, peer, 25000001, parent, now-180)
			addHeadTestBlock(t, peer, 25000002, oldHash, now-2)
			first.observed, peer.observed = old, fresh
			tag, expected := "finalized", freshHash
			switch tc.scenario {
			case "healthy":
				first.observed = fresh
			case "safe-tag":
				tag = "safe"
			case "latest-tag":
				tag = "latest"
			case "exact-history":
				tag, expected = old, oldHash
			case "both-stale":
				peer.observed = old
			case "wrong-genesis":
				peer.chain.Genesis = common.Hash{}.Hex()
			case "future-primary":
				first.observed, _ = addHeadTestBlock(t, first, 25000003, freshHash, now+90)
			case "future-peer":
				peer.observed, _ = addHeadTestBlock(t, peer, 25000003, freshHash, now+90)
			case "invalid-hash":
				peer.corruptSettling.Store(true)
			case "same-height-fork":
				peer.observed, _ = addHeadTestBlock(t, peer, 25000001, parent, now-2)
			case "peer-rewrote-old":
				addHeadTestBlock(t, peer, 25000001, parent, now-181)
			case "primary-rewrote-fresh":
				addHeadTestBlock(t, first, 25000002, oldHash, now-3)
			case "header-limit":
				first.chain.NativeProof.MaxHeaders = 2
			}
			primaryURL := first.serve(t).URL
			urls := []string{primaryURL, peer.serve(t).URL}
			if tc.scenario == "only-duplicate" {
				urls[1] = primaryURL
			}
			a := &Adapter{Client: rpc.New(urls, 5*time.Second, 16<<20), Chain: first.chain, OnlineMaxAgeMS: 60000}
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			if tc.scenario == "byte-limit" {
				limits := nativeProofTestLimits()
				probe := newNativeHeadProbe(limits, tag, a.OnlineMaxAgeMS)
				used, err := readNativeProofByProvider(ctx, a, limits, func(reader *nativeProofReader) (int, error) {
					_, err := probe.selectView(reader, tag)
					return limits.MaxBytes - reader.budget.remaining, err
				})
				if err != nil {
					t.Fatal(err)
				}
				a.Chain.NativeProof.MaxBytes = used - 1
				peer.tagReads.Store(0)
			}
			tagCalls := 0
			a.Client.SetRecorder(func(_ context.Context, _, method string, params json.RawMessage, _ []byte) error {
				if method != "eth_getBlockByNumber" {
					return nil
				}
				var p []json.RawMessage
				var observed string
				if err := json.Unmarshal(params, &p); err != nil || len(p) != 2 || json.Unmarshal(p[0], &observed) != nil {
					return errors.New("invalid block request")
				}
				if movingHeadTag(observed) {
					if observed != tag {
						return errors.New("confirmation tag changed")
					}
					tagCalls++
					if tagCalls == 2 {
						switch tc.scenario {
						case "record-failed":
							// A wrapped recorder failure remains fatal even if its own
							// backend happens to report a stale timestamp.
							return bootstrap.ErrBaselineTooOld
						case "canceled":
							cancel()
						}
					}
				}
				return nil
			})
			ref, _, _, err := a.ReadComplete(ctx, tag)
			if tc.wantErr != "" {
				if err == nil || err.Error() != tc.wantErr || first.fullReads.Load()+peer.fullReads.Load() != 0 {
					t.Fatalf("expected %s before body I/O, got %v, full reads %d/%d", tc.wantErr, err, first.fullReads.Load(), peer.fullReads.Load())
				}
			} else if err != nil || ref.Hash != expected.Hex() || first.fullReads.Load() == 0 || peer.fullReads.Load() == 0 {
				t.Fatalf("expected %s with both body witnesses, got %s, error %v", expected, ref.Hash, err)
			}
			if got := peer.tagReads.Load(); got != tc.peerTags {
				t.Fatalf("peer moving-tag reads %d, expected %d", got, tc.peerTags)
			}
		})
	}
}

func TestNativeReadCompleteUsesAnAlternateMovingHeadAndStillWitnessesTheBody(t *testing.T) {
	first, second := newNativeHeadEndpoint(), newNativeHeadEndpoint()
	stamp := time.Now().Unix() - 2
	number, hash := addHeadTestBlock(t, first, 25000001, common.HexToHash(first.chain.Genesis), stamp)
	addHeadTestBlock(t, second, 25000001, common.HexToHash(first.chain.Genesis), stamp)
	first.observed, second.observed = number, number
	first.unavailableTag = true
	a := &Adapter{Client: rpc.New([]string{first.serve(t).URL, second.serve(t).URL}, 5*time.Second, 16<<20),
		Chain: first.chain, OnlineMaxAgeMS: 60000}
	ref, _, _, err := a.ReadComplete(context.Background(), "finalized")
	if err != nil || ref.Hash != hash.Hex() || first.tagReads.Load() != 1 || second.tagReads.Load() != 1 {
		t.Fatalf("moving head = %+v, %v; tag reads %d/%d", ref, err, first.tagReads.Load(), second.tagReads.Load())
	}
	if first.fullReads.Load() == 0 || second.fullReads.Load() == 0 {
		t.Fatalf("publication skipped a source witness: %d/%d", first.fullReads.Load(), second.fullReads.Load())
	}
	ids := a.Client.Providers()
	ctx, read := rpc.TrackBaselineRead(t.Context(), ids[1].ID)
	witnesses := first.fullReads.Load()
	ref, _, err = a.ReadState(ctx, "finalized", false)
	if err != nil || ref.Hash != hash.Hex() || first.tagReads.Load() != 1 || second.tagReads.Load() != 2 {
		t.Fatalf("preferred native head = %+v, %v; tag reads %d/%d", ref, err, first.tagReads.Load(), second.tagReads.Load())
	}
	if id, mixed := read.Result(); id != ids[1].ID || mixed || first.fullReads.Load() <= witnesses {
		t.Fatalf("native primary %q mixed=%v, first witness reads %d -> %d", id, mixed, witnesses, first.fullReads.Load())
	}
}

func TestNativeMovingProofFailoverPinsTheObservedTarget(t *testing.T) {
	for _, mode := range []string{"identity", "body", "conflict"} {
		t.Run(mode, func(t *testing.T) {
			first, peer := newNativeHeadEndpoint(), newNativeHeadEndpoint()
			stamp := time.Now().Unix() - 3
			id, hash := addHeadTestBlock(t, first, 25000001, common.HexToHash(first.chain.Genesis), stamp)
			addHeadTestBlock(t, peer, 25000001, common.HexToHash(first.chain.Genesis), stamp)
			later, laterHash := addHeadTestBlock(t, peer, 25000002, hash, stamp+1)
			first.observed, peer.observed = id, later
			want := hash
			var wantPeerTags int32
			if mode == "identity" {
				first.unavailableIdentity = true
				want, wantPeerTags = laterHash, 1
			} else {
				first.unavailableBody = 1
			}
			if mode == "conflict" {
				addHeadTestBlock(t, peer, 25000001, common.HexToHash(first.chain.Genesis), stamp-1)
			}
			a := &Adapter{Client: rpc.New([]string{first.serve(t).URL, peer.serve(t).URL}, 5*time.Second, 16<<20),
				Chain: first.chain, OnlineMaxAgeMS: 60000}
			proof, err := a.ReadNativeSettledBlockProof(context.Background(), "finalized", nativeProofTestLimits())
			if mode == "conflict" {
				if err == nil || err.Error() != "NATIVE_HEAD_PROVIDER_DISAGREEMENT" || peer.fullReads.Load() != 0 {
					t.Fatalf("expected fixed height conflict before body reads, got %v with %d reads", err, peer.fullReads.Load())
				}
			} else if err != nil || proof.ObservedHead == nil || proof.ObservedHead.Hash != want.Hex() || proof.Block.Hash != want.Hex() {
				t.Fatalf("settled proof = %s, %v, want %s", proof.Block.Hash, err, want.Hex())
			}
			if peer.tagReads.Load() != wantPeerTags {
				t.Fatalf("peer moving tag reads = %d, want %d", peer.tagReads.Load(), wantPeerTags)
			}
		})
	}
}

func TestQuoteHeadBankRejectsReusedHashes(t *testing.T) {
	bank := domain.BlockRef{ChainKey: "evm:1", Number: 100, Hash: common.HexToHash("0xab").Hex(), ParentHash: common.HexToHash("0x99").Hex()}
	parent, tip := common.HexToHash("0x101").Hex(), common.HexToHash("0x102").Hex()
	for _, tc := range []struct {
		name         string
		number       uint64
		hash, parent string
		valid        bool
	}{
		{"same bank", 100, bank.Hash, bank.ParentHash, true},
		{"child", 101, parent, bank.Hash, true},
		{"later block", 102, tip, parent, true},
		{"reused bank hash", 102, bank.Hash[:64] + "AB", parent, false},
		{"self parent", 102, tip, tip, false},
		{"wrong child parent", 101, tip, parent, false},
		{"skipped parent", 102, tip, bank.Hash, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			head := bank
			head.Number, head.Hash, head.ParentHash = tc.number, tc.hash, tc.parent
			got, err := checkQuoteHeadBank(head, bank, func(tag string) (domain.BlockRef, error) {
				if tag == "0x65" {
					return domain.BlockRef{ChainKey: bank.ChainKey, Number: 101, Hash: parent, ParentHash: bank.Hash}, nil
				}
				if tag != "0x64" {
					t.Fatalf("unexpected bank tag %s", tag)
				}
				return bank, nil
			})
			if tc.valid {
				if err != nil || got != head {
					t.Fatalf("head = %+v, %v", got, err)
				}
			} else if err == nil || err.Error() != "QUOTE_HEAD_BANK_MISMATCH" {
				t.Fatalf("expected bank mismatch, got %+v, %v", got, err)
			}
		})
	}
}

func TestQuoteHeadRequiresCompleteAncestry(t *testing.T) {
	for _, profile := range []string{"", ChainNativeCommitmentsV2} {
		for _, fault := range []string{"valid", "fork", "missing", "height", "timestamp", "budget", "failover"} {
			t.Run(profile+"/"+fault, func(t *testing.T) {
				f := newNativeHeadEndpoint()
				stamp := time.Now().Unix() - 10
				base, hash := addHeadTestBlock(t, f, 25000001, common.HexToHash(f.chain.Genesis), stamp)
				bank := headTestReference(t, f, base)
				if fault == "fork" {
					hash = common.HexToHash("0xabc")
				}
				middle, parent := addHeadTestBlock(t, f, 25000002, hash, stamp+1)
				f.observed, _ = addHeadTestBlock(t, f, 25000003, parent, stamp+2)
				var peer *normalNativeFixture
				switch fault {
				case "height":
					f.headers[middle] = f.headers[base]
				case "timestamp":
					middle, parent = addHeadTestBlock(t, f, 25000002, hash, stamp+3)
					f.observed, _ = addHeadTestBlock(t, f, 25000003, parent, stamp+2)
				case "missing":
					f.unavailableHeader = middle
				case "budget":
					f.chain.NativeProof.MaxHeaders = 2
					if profile == "" {
						f.observed, _ = addHeadTestBlock(t, f, 25000513, parent, stamp+2)
					}
				case "failover":
					f.unavailableHeader = middle
					peer = newNativeHeadEndpoint()
					peer.headers = f.headers
					peer.unavailableTag = true
				}
				urls := []string{f.serve(t).URL}
				if peer != nil {
					urls = append(urls, peer.serve(t).URL)
				}
				chain := f.chain
				chain.BlockIntegrity = profile
				a := &Adapter{Client: rpc.New(urls, 5*time.Second, 16<<20), Chain: chain}
				head, err := a.QuoteHead(t.Context(), bank)
				if fault == "valid" || fault == "failover" {
					if err != nil || head != headTestReference(t, f, f.observed) || peer != nil && peer.tagReads.Load() != 0 {
						t.Fatalf("unexpected tip %+v, %v", head, err)
					}
				} else if err == nil || head != (domain.BlockRef{}) {
					t.Fatalf("accepted invalid ancestry %+v", head)
				}
			})
		}
	}
}

func TestNativeQuoteHeadFailoverConfirmsThePinnedBankAndTip(t *testing.T) {
	first, peer := newNativeHeadEndpoint(), newNativeHeadEndpoint()
	stamp := time.Now().Unix() - 3
	parent := common.HexToHash(first.chain.Genesis)
	bankHeight, bankHash := addHeadTestBlock(t, first, 25000001, parent, stamp)
	tipHeight, tipHash := addHeadTestBlock(t, first, 25000002, bankHash, stamp+1)
	addHeadTestBlock(t, peer, 25000001, parent, stamp)
	addHeadTestBlock(t, peer, 25000002, bankHash, stamp+1)
	peer.observed, _ = addHeadTestBlock(t, peer, 25000003, tipHash, stamp+2)
	first.observed, first.unavailableHeader = tipHeight, bankHeight
	var raw RawBlock
	if err := json.Unmarshal(first.headers[bankHeight], &raw); err != nil {
		t.Fatal(err)
	}
	bank, err := blockReference(first.chain.Key, raw)
	if err != nil {
		t.Fatal(err)
	}
	a := &Adapter{Client: rpc.New([]string{first.serve(t).URL, peer.serve(t).URL}, 5*time.Second, 16<<20), Chain: first.chain}
	head, err := a.QuoteHead(context.Background(), bank)
	if err != nil || head.Hash != tipHash.Hex() || peer.tagReads.Load() != 0 {
		t.Fatalf("quote head = %+v, %v; peer moving-tag reads %d", head, err, peer.tagReads.Load())
	}
}

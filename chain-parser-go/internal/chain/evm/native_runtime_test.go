package evm

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type nativeDutyKey struct{}
type normalNativeFixture struct {
	chain               config.Chain
	target              RawBlock
	headers             map[string]json.RawMessage
	full                map[string]json.RawMessage
	receipts            map[string][]Receipt
	observed            string
	observedOverride    atomic.Pointer[json.RawMessage]
	corruptSettling     atomic.Bool
	unavailableIdentity bool
	unavailableTag      bool
	unavailableHeader   string
	unavailableBody     int32
	unavailableReceipts bool
	fullReads           atomic.Int32
	receiptReads        atomic.Int32
	tagReads            atomic.Int32
	stateReads          atomic.Int32
}

func newNormalNativeFixture(t *testing.T, name string) *normalNativeFixture {
	t.Helper()
	v := loadChainReceiptVector(t, name)
	genesis, _ := knownBodyGenesis(v.ChainKey)
	encoded, _ := json.Marshal(map[string]any{"key": v.ChainKey, "genesis_hash": genesis, "block_integrity": ChainNativeCommitmentsV2, "receipts_mode": "bulk-auto", "native_proof": map[string]any{"max_bytes": 16 << 20, "max_headers": 64, "max_window_blocks": 16, "max_transactions": 4096, "max_lookahead": 32}})
	var chain config.Chain
	if err := json.Unmarshal(encoded, &chain); err != nil {
		t.Fatal(err)
	}
	f := &normalNativeFixture{chain: chain, target: v.Block, headers: map[string]json.RawMessage{v.Block.Number: retainedChainHeader(t, name)}, full: map[string]json.RawMessage{v.Block.Number: retainedFullChainBlock(t, name)}, receipts: map[string][]Receipt{v.Block.Hash: v.Receipts}, observed: v.Block.Number}
	if name == "optimism-regolith" {
		addRegolithTestParent(t, f)
	}
	if name == "avalanche-current" {
		_, proof := retainedSAEProof(t)
		for _, raw := range proof.Headers {
			var b RawBlock
			json.Unmarshal(raw, &b)
			f.headers[b.Number] = raw
		}
		f.observed = "0x5f06ad2"
	}
	return f
}
func (f *normalNativeFixture) serve(t *testing.T) *httptest.Server {
	t.Helper()
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var req struct {
			Method string
			Params []json.RawMessage
		}
		if err := json.NewDecoder(r.Body).Decode(&req); err != nil {
			t.Error(err)
			return
		}
		var result any
		switch req.Method {
		case "eth_chainId":
			if f.unavailableIdentity {
				http.Error(w, "unavailable", http.StatusServiceUnavailable)
				return
			}
			ids := map[string]string{"evm:1": "0x1", "evm:43114": "0xa86a", "evm:42161": "0xa4b1", "evm:137": "0x89", "evm:10": "0xa", "evm:8453": "0x2105"}
			result = ids[f.chain.Key]
		case "eth_getBlockByNumber", "eth_getBlockByHash":
			var tag string
			var full bool
			if len(req.Params) != 2 || json.Unmarshal(req.Params[0], &tag) != nil || json.Unmarshal(req.Params[1], &full) != nil {
				t.Error("invalid fixture block request", req.Method, req.Params)
				http.Error(w, "invalid block request", http.StatusBadRequest)
				return
			}
			if req.Method == "eth_getBlockByHash" {
				blocks := f.headers
				if full {
					blocks = f.full
				}
				for _, raw := range blocks {
					var block struct{ Hash string }
					if json.Unmarshal(raw, &block) == nil && block.Hash == tag {
						result = raw
						break
					}
				}
				break
			}
			if tag == "0x0" {
				result = map[string]any{"hash": f.chain.Genesis}
			} else {
				if tag == "latest" || tag == "safe" || tag == "finalized" {
					f.tagReads.Add(1)
					if f.unavailableTag {
						http.Error(w, "unavailable", http.StatusServiceUnavailable)
						return
					}
					tag = f.observed
				}
				if full {
					if f.fullReads.Add(1) <= f.unavailableBody {
						fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"error":{"code":-32000}}`)
						return
					}
					result = f.full[tag]
				} else {
					if f.unavailableHeader != "" && tag == f.unavailableHeader {
						http.Error(w, "unavailable", http.StatusServiceUnavailable)
						return
					}
					raw := f.headers[tag]
					if override := f.observedOverride.Load(); tag == f.observed && override != nil {
						raw = *override
					}
					if f.corruptSettling.Load() && tag == f.observed {
						var h map[string]json.RawMessage
						json.Unmarshal(raw, &h)
						h["stateRoot"], _ = json.Marshal("0x" + strings.Repeat("11", 32))
						raw, _ = json.Marshal(h)
					}
					result = raw
				}
			}
		case "eth_getBlockReceipts":
			f.receiptReads.Add(1)
			if f.unavailableReceipts {
				fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"error":{"code":-32000}}`)
				return
			}
			var hash string
			json.Unmarshal(req.Params[0], &hash)
			result = f.receipts[hash]
		case "eth_getTransactionReceipt":
			var hash string
			json.Unmarshal(req.Params[0], &hash)
			for _, rs := range f.receipts {
				for _, receipt := range rs {
					if receipt.TxHash == hash {
						result = receipt
					}
				}
			}
		case "eth_call":
			f.stateReads.Add(1)
			var call struct{ Data string }
			json.Unmarshal(req.Params[0], &call)
			switch call.Data {
			case "0x0dfe1681":
				result = "0x" + strings.Repeat("0", 24) + strings.Repeat("a", 40)
			case "0xd21220a7":
				result = "0x" + strings.Repeat("0", 24) + strings.Repeat("b", 40)
			default:
				result = "0x" + fmt.Sprintf("%064x%064x%064x", 100, 200, 0)
			}
		default:
			t.Error("unexpected normal native RPC", req.Method)
		}
		json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1, "result": result})
	}))
	t.Cleanup(server.Close)
	return server
}
func (f *normalNativeFixture) adapter(t *testing.T) *Adapter {
	server := f.serve(t)
	a := &Adapter{Client: rpc.New([]string{server.URL}, 15*time.Second, 16<<20), Chain: f.chain}
	a.Client.SetRecorder(func(ctx context.Context, _, _ string, _ json.RawMessage, _ []byte) error {
		if ctx.Value(nativeDutyKey{}) == nil {
			return fmt.Errorf("native duty context lost")
		}
		return nil
	})
	return a
}

func TestNativeReadCompleteRetriesNumberedBodyUnavailable(t *testing.T) {
	for _, unavailable := range []int32{1, 3} {
		t.Run(fmt.Sprint(unavailable), func(t *testing.T) {
			f := newNativeHeadEndpoint()
			height, hash := addHeadTestBlock(t, f, 25000001, common.HexToHash(f.chain.Genesis), time.Now().Unix()-2)
			f.unavailableBody = unavailable
			a := f.adapter(t)
			if err := a.Client.SetPolicy(rpc.Policy{MaxAttempts: 3}); err != nil {
				t.Fatal(err)
			}
			ctx := context.WithValue(context.Background(), nativeDutyKey{}, "numbered-body-retry")
			ref, _, _, err := a.ReadComplete(ctx, height)
			if unavailable == 1 {
				if err != nil || ref.Hash != hash.Hex() || f.fullReads.Load() < 2 {
					t.Fatalf("numbered block retry failed: block=%v err=%v reads=%d", ref, err, f.fullReads.Load())
				}
			} else if rpc.Classify(err) != rpc.Unavailable || f.fullReads.Load() != 3 {
				t.Fatalf("numbered block retry did not stop: err=%v reads=%d", err, f.fullReads.Load())
			}
		})
	}
}

func TestFixedNativeProofRestartsOnAlternateProviderAndChargesFailedAttempt(t *testing.T) {
	primary := newNormalNativeFixture(t, "arbitrum")
	secondary := newNormalNativeFixture(t, "arbitrum")
	primary.unavailableBody = 16
	primary.unavailableReceipts = true
	left, right := primary.serve(t), secondary.serve(t)
	limits, err := NativeRuntimeLimits(primary.chain)
	if err != nil {
		t.Fatal(err)
	}
	ctx := context.Background()
	control := Adapter{Client: rpc.New([]string{right.URL}, 10*time.Second, 16<<20), Chain: primary.chain}
	a := Adapter{Client: rpc.New([]string{left.URL, right.URL}, 10*time.Second, 16<<20), Chain: primary.chain}
	before, err := control.ReadNativeBlockProof(ctx, primary.target.Number, limits)
	if err != nil {
		t.Fatal(err)
	}
	proof, err := a.ReadNativeBlockProof(ctx, primary.target.Number, limits)
	if err != nil || proof.Block.Hash != before.Block.Hash || proof.ProofBytesUsed <= before.ProofBytesUsed {
		t.Fatalf("alternate body did not retain the failed attempt's byte charge: %v", err)
	}
	got, err := a.readNativeReceiptCoverageCached(ctx, proof.Block, "bulk-auto", limits, &proof)
	if err != nil || !got.CanonicalReceiptsProven || got.CanonicalBlock.Hash != before.Block.Hash ||
		primary.receiptReads.Load() == 0 || secondary.receiptReads.Load() == 0 {
		t.Fatalf("alternate receipts did not prove the same target: %v", err)
	}

	invalid := newNormalNativeFixture(t, "arbitrum")
	invalid.full[invalid.target.Number] = json.RawMessage(`{"transactions":{}}`)
	reads := secondary.fullReads.Load()
	a.Client = rpc.New([]string{invalid.serve(t).URL, right.URL}, 10*time.Second, 16<<20)
	_, err = a.ReadNativeBlockProof(ctx, invalid.target.Number, limits)
	if err == nil || rpc.Classify(err) != rpc.InvalidResponse || secondary.fullReads.Load() != reads {
		t.Fatalf("invalid body was allowed to fail over: %v", err)
	}
}

func TestNormalNativeReadCompleteUsesActualPublicCommitments(t *testing.T) {
	for _, name := range []string{"avalanche-current", "arbitrum", "polygon-synthetic"} {
		t.Run(name, func(t *testing.T) {
			f := newNormalNativeFixture(t, name)
			a := f.adapter(t)
			called := false
			a.OnComplete = func(ctx context.Context, b RawBlock, receipts []Receipt) error {
				called = true
				if ctx.Value(nativeDutyKey{}) != "baseline" {
					t.Fatal("callback responsibility context changed")
				}
				if b.NativeCoverage == nil || b.NativeCoverage.Evidence == nil || b.CurrentStateAnchor == nil {
					t.Fatal("normal callback lost native authority")
				}
				if name == "avalanche-current" && (b.ObservedHead == nil || b.ObservedHead.Number != f.observed || b.CurrentStateAnchor.Height != 99642059 || b.CurrentStateAnchor.StateRoot == "0x6161d53cfdeb11a266d4f3fb2f31ed97e6ceefce0bbe088f3ecf5d1233c5a3a9") {
					t.Fatal("SAE normal anchor used head/stale state root", b)
				}
				if name == "polygon-synthetic" && (len(receipts) != 389 || len(b.NativeCoverage.SystemObservations) != 1) {
					t.Fatal("system observations leaked into canonical receipts")
				}
				return nil
			}
			ctx := context.WithValue(context.Background(), nativeDutyKey{}, "baseline")
			ref, pools, facts, err := a.ReadComplete(ctx, "latest")
			if err != nil {
				t.Fatal(err)
			}
			if ref.Hash != f.target.Hash || len(pools) != 0 || len(facts) != 0 || !called {
				t.Fatal("normal pipeline did not publish proved execution", ref, called)
			}
			if f.fullReads.Load() != 2 {
				t.Fatal("body proof cache did not avoid target refetch", f.fullReads.Load())
			}
		})
	}
}

func TestCommittedReceiptRecoveryUsesTheJournalBlockWithoutAnOnlineOriginProof(t *testing.T) {
	f := newNormalNativeFixture(t, "optimism-regolith")
	a := f.adapter(t)
	a.Chain.OPOrigin = &config.OPOriginConfig{}
	a.OPOriginProofFile = t.TempDir() + "/missing-origin-proof.json"
	a.OnComplete = func(context.Context, RawBlock, []Receipt) error {
		t.Fatal("receipt recovery called the online publication hook")
		return nil
	}
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "catalog-recovery")
	expected, err := blockReference(a.Chain.Key, f.target)
	if err != nil {
		t.Fatal(err)
	}
	wrong := expected
	wrong.ParentHash = "0x" + strings.Repeat("11", 32)
	if _, _, err = a.ReadCommittedReceipts(ctx, wrong, 16); !errors.Is(err, ErrCommittedReceiptAnchor) {
		t.Fatalf("different parent passed the owner anchor check: %v", err)
	}
	if _, _, err = a.ReadCommittedReceipts(ctx, expected, 1); !errors.Is(err, ErrCommittedReceiptLimit) {
		t.Fatalf("receipt limit was ignored: %v", err)
	}
	if f.receiptReads.Load() != 0 {
		t.Fatal("invalid opening blocks triggered receipt reads")
	}
	header, receipts, err := a.ReadCommittedReceipts(ctx, expected, 16)
	if err != nil || header.Hash != expected.Hash || header.NativeCoverage == nil ||
		header.NativeCoverage.Evidence == nil || len(receipts) != len(f.target.Transactions) || f.stateReads.Load() != 0 {
		t.Fatalf("committed receipt recovery did not retain native proof: %v", err)
	}
}

func TestNormalNativeRejectsWrongSettlingAndAffectedSystemBeforePoolIO(t *testing.T) {
	for _, fault := range []string{"settling", "affected-system"} {
		t.Run(fault, func(t *testing.T) {
			name := "avalanche-current"
			if fault == "affected-system" {
				name = "polygon-synthetic"
			}
			f := newNormalNativeFixture(t, name)
			f.corruptSettling.Store(fault == "settling")
			a := f.adapter(t)
			if fault == "affected-system" {
				a.Chain.Pools = []config.PoolConfig{{ID: "0x1fdeaf938267ca43388ed1fdb879eaf91e920c7a", Protocol: "uniswap-v2", Token0: "0x" + strings.Repeat("a", 40), Token1: "0x" + strings.Repeat("b", 40), FeeNumerator: 997, FeeDenominator: 1000}}
			}
			callbacks := 0
			a.OnComplete = func(context.Context, RawBlock, []Receipt) error { callbacks++; return nil }
			_, _, _, err := a.ReadComplete(context.WithValue(context.Background(), nativeDutyKey{}, "reorg"), "latest")
			if err == nil {
				t.Fatal("normal pipeline admitted bad native proof")
			}
			if callbacks != 0 || f.stateReads.Load() != 0 {
				t.Fatal("unqualified proof reached state/callback")
			}
		})
	}
}
func TestNormalNativeUnrelatedSystemDoesNotGloballyStopProvedScope(t *testing.T) {
	f := newNormalNativeFixture(t, "polygon-synthetic")
	a := f.adapter(t)
	a.Chain.Pools = []config.PoolConfig{{ID: "0x28c96a719edc7c1ba3fb1bafcadf470ace9dfd75", Protocol: "uniswap-v2", Token0: "0x" + strings.Repeat("a", 40), Token1: "0x" + strings.Repeat("b", 40), FeeNumerator: 997, FeeDenominator: 1000}}
	_, pools, _, err := a.ReadComplete(context.WithValue(context.Background(), nativeDutyKey{}, "baseline"), "latest")
	if err != nil {
		t.Fatal(err)
	}
	if len(pools) != 1 || f.stateReads.Load() != 3 {
		t.Fatal(pools, f.stateReads.Load())
	}
}
func TestNativeHistoryArchiveSurvivesUnavailableWitness(t *testing.T) {
	primary := newNormalNativeFixture(t, "arbitrum")
	unavailable := newNormalNativeFixture(t, "arbitrum")
	unavailable.unavailableBody = 100
	healthy := newNormalNativeFixture(t, "arbitrum")
	primaryURL, unavailableURL, healthyURL := primary.serve(t).URL, unavailable.serve(t).URL, healthy.serve(t).URL
	adapter := &Adapter{Chain: primary.chain, Client: rpc.New([]string{primaryURL}, 5*time.Second, 16<<20)}
	var archived NativeHistoryEvidence
	adapter.OnHistoryEvidence = func(_ context.Context, evidence NativeHistoryEvidence) error {
		archived = evidence
		return nil
	}
	ctx := t.Context()
	tag := primary.target.Number
	if _, _, err := adapter.ReadFactsAndCatalog(ctx, tag); err != nil {
		t.Fatal(err)
	}

	adapter.Client = rpc.New([]string{primaryURL, unavailableURL}, 5*time.Second, 16<<20)
	if _, _, used, err := adapter.ReprojectHistory(ctx, tag, archived); err == nil || !used || errors.Is(err, ErrHistoryArchiveIncompatible) {
		t.Fatalf("witness availability invalidated a usable archive: used=%v err=%v", used, err)
	}

	adapter.Client = rpc.New([]string{primaryURL, unavailableURL, healthyURL}, 5*time.Second, 16<<20)
	if _, _, used, err := adapter.ReprojectHistory(ctx, tag, archived); err != nil || !used {
		t.Fatalf("two available witnesses could not reproject the same archive: used=%v err=%v", used, err)
	}
	if healthy.fullReads.Load() != 2 {
		t.Fatalf("backup witness did not complete its opening and closing reads: %d", healthy.fullReads.Load())
	}

	conflicting := newNormalNativeFixture(t, "arbitrum")
	conflicting.receipts[conflicting.target.Hash][0].BlockNumber = "0x1"
	adapter.Client = rpc.New([]string{primaryURL, healthyURL, conflicting.serve(t).URL}, 5*time.Second, 16<<20)
	if _, _, used, err := adapter.ReprojectHistory(ctx, tag, archived); err == nil || !used {
		t.Fatalf("two matching witnesses overruled invalid receipt evidence: used=%v err=%v", used, err)
	}
	adapter.Client = rpc.New([]string{primaryURL, healthyURL}, 5*time.Second, 16<<20)

	limits, err := NativeRuntimeLimits(adapter.Chain)
	if err != nil {
		t.Fatal(err)
	}
	localFailure := errors.New("committed history lookup failed")
	lookup := WithBlockReferenceCheck(ctx, func(domain.BlockRef) error { return localFailure })
	if _, err = verifyHistoryArchiveReceipts(lookup, adapter.Chain.Key, archived.Block, archived.Evidence, limits); !errors.Is(err, localFailure) || errors.Is(err, ErrHistoryArchiveIncompatible) {
		t.Fatalf("local read failure invalidated the archive: %v", err)
	}

	obsolete := archived
	obsolete.Evidence.SchemaVersion = 0
	if _, _, used, err := adapter.ReprojectHistory(ctx, tag, obsolete); !used || !errors.Is(err, ErrHistoryArchiveIncompatible) {
		t.Fatalf("obsolete receipt evidence was not marked for replacement: used=%v err=%v", used, err)
	}
}

func TestNormalNativeHistoryExactHeightKeepsSuccessorEvidence(t *testing.T) {
	f := newNormalNativeFixture(t, "avalanche-current")
	var proof SAEExecutionProof
	if err := json.Unmarshal(readChainReceiptArtifact(t, "avalanche-current", "settlement-multi.json"), &proof); err != nil {
		t.Fatal(err)
	}
	for _, h := range proof.Headers {
		var block RawBlock
		json.Unmarshal(h, &block)
		f.headers[block.Number] = h
	}
	for _, window := range proof.Window {
		var fields map[string]json.RawMessage
		json.Unmarshal(window.Header, &fields)
		fields["transactions"], _ = json.Marshal(window.TransactionsJSON)
		full, _ := json.Marshal(fields)
		var block RawBlock
		json.Unmarshal(window.Header, &block)
		f.full[block.Number] = full
		f.receipts[block.Hash] = window.Receipts
	}
	a := f.adapter(t)
	captured := 0
	var archived NativeHistoryEvidence
	a.OnHistoryEvidence = func(ctx context.Context, e NativeHistoryEvidence) error {
		captured++
		if ctx.Value(nativeDutyKey{}) != "history" || e.NativeSemanticsID == "" || e.Evidence.SAE == nil || e.Block.Number != "0x5f06acc" {
			t.Fatal("history lost exact native proof", e)
		}
		archived = e
		_, _, err := VerifyNativeHistoryEvidence(ctx, a.Chain, e)
		return err
	}
	batch, _, err := a.ReadFactsAndCatalog(context.WithValue(context.Background(), nativeDutyKey{}, "history"), "0x5f06acc")
	if err != nil {
		t.Fatal(err)
	}
	if len(batch.Blocks) != 1 || batch.Blocks[0].Block.Number != 99642060 || batch.DecoderVersion != "uniswap-v2/1" || captured != 1 {
		t.Fatal("history silently reanchored or lost evidence", batch, captured)
	}
	historyCtx := context.WithValue(context.Background(), nativeDutyKey{}, "history")
	reprojected, _, usedArchive, err := a.ReprojectHistory(historyCtx, archived.Block.Number, archived)
	if err != nil || !usedArchive || captured != 2 {
		t.Fatal("canonical archive did not reproject", captured, err)
	}
	if err = verifyHistoryProjection(batch, reprojected, "HISTORY_REPLAY_CHANGED"); err != nil {
		t.Fatal(err)
	}
	nextChain := a.Chain
	nextChain.Pools = append(append([]config.PoolConfig(nil), a.Chain.Pools...), config.PoolConfig{
		ID: "0x" + strings.Repeat("ab", 20), Protocol: "uniswap-v2", Token0: "token0", Token1: "token1",
	})
	next := a.CopyWithChain(nextChain)
	var expanded NativeHistoryEvidence
	next.OnHistoryEvidence = func(ctx context.Context, e NativeHistoryEvidence) error {
		expanded = e
		_, _, err := VerifyNativeHistoryEvidence(ctx, nextChain, e)
		return err
	}
	if _, err = archived.ValidateEnvelope(nextChain); err == nil {
		t.Fatal("original facts accepted as an expanded history dataset")
	}
	readsBeforeReplay := f.receiptReads.Load()
	if _, _, usedArchive, err = next.ReprojectHistory(historyCtx, archived.Block.Number, archived); err != nil || !usedArchive {
		t.Fatal(usedArchive, err)
	}
	if expanded.DatasetID == "" || expanded.DatasetID == archived.DatasetID ||
		expanded.ScopeDatasetID == archived.ScopeDatasetID || f.receiptReads.Load() != readsBeforeReplay {
		t.Fatal("expanded history did not bind a new dataset to the original receipts", expanded.DatasetID)
	}
	stale := archived
	stale.Block.ParentHash = "0x" + strings.Repeat("bc", 32)
	stale.Facts.Blocks = append([]domain.FactBlock(nil), archived.Facts.Blocks...)
	stale.Facts.Blocks[0].Block.ParentHash = stale.Block.ParentHash
	fullBefore := f.fullReads.Load()
	if _, _, err := a.ReadFactsAndCatalog(historyCtx, stale.Block.Number); err != nil {
		t.Fatal(err)
	}
	directFullReads := f.fullReads.Load() - fullBefore
	fullBefore = f.fullReads.Load()
	receiptsBefore := f.receiptReads.Load()
	recovered, _, usedArchive, err := a.ReprojectHistory(historyCtx, stale.Block.Number, stale)
	if err != nil || usedArchive || f.fullReads.Load()-fullBefore != directFullReads || f.receiptReads.Load() <= receiptsBefore {
		t.Fatal("stale archive did not switch to fresh evidence within the opening session", usedArchive, err)
	}
	if err = verifyHistoryProjection(batch, recovered, "HISTORY_RECOVERY_CHANGED"); err != nil {
		t.Fatal(err)
	}
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "baseline")
	if _, _, err := a.ReadState(ctx, "0x5f06acc", false); err == nil || !strings.Contains(err.Error(), "EXECUTION_STATE_TARGET_NOT_DIRECTLY_SETTLED") {
		t.Fatal("state read attributed multiwindow end state to the earlier exact height", err)
	}
	// Named head selects the execution window end, where the successor state
	// root applies, while the exact historical request above stays unchanged.
	f.observed = "0x5f06ad4"
	ref, _, err := a.ReadState(ctx, "latest", false)
	if err != nil || ref.Number != 99642061 {
		t.Fatal("named head failed to select the directly settled window end", ref, err)
	}
	readsBefore := f.fullReads.Load()
	settled, _, window, err := a.ReadSettlement(ctx, 99642060, ref)
	if err != nil || settled != ref || len(window.Blocks) != 2 || window.Blocks[0].Block.Number != 99642060 ||
		window.Blocks[1].Block != ref || window.Blocks[1].Block.ParentHash != window.Blocks[0].Block.Hash {
		t.Fatal(settled, window, err)
	}
	if reads := f.fullReads.Load() - readsBefore; reads != 3 {
		t.Fatalf("expected two execution bodies and one final state anchor recheck, got %d reads", reads)
	}
	intermediate := window.Blocks[0].Block
	if _, _, _, err = a.ReadSettlement(ctx, intermediate.Number, intermediate); err == nil || err.Error() != "SAE_SETTLEMENT_WINDOW_BOUNDARY" {
		t.Fatal("accepted partial execution window", err)
	}
}

func TestNormalNativeFinalAnchorRechecksSettlingAuthority(t *testing.T) {
	f := newNormalNativeFixture(t, "avalanche-current")
	a := f.adapter(t)
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "reorg")
	b, err := a.Block(ctx, f.target.Number)
	if err != nil {
		t.Fatal(err)
	}
	b, _, err = a.ReadQualifiedReceipts(ctx, b, true)
	if err != nil {
		t.Fatal(err)
	}
	// Change only the successor after successful receipt verification; a stable
	// execution target does not make an orphaned settling header canonical.
	f.corruptSettling.Store(true)
	if err = a.RecheckQualifiedBlock(ctx, b); err == nil {
		t.Fatal("final anchor ignored orphaned/tampered settling authority")
	}
}

func TestSAESettlementBindsTheVerifiedWindowEndBody(t *testing.T) {
	ctx := context.Background()
	f := newNormalNativeFixture(t, "avalanche-current")
	limits, err := NativeRuntimeLimits(f.chain)
	if err != nil {
		t.Fatal(err)
	}
	var proof SAEExecutionProof
	if err = json.Unmarshal(readChainReceiptArtifact(t, "avalanche-current", "settlement-multi.json"), &proof); err != nil {
		t.Fatal(err)
	}
	var first, last RawBlock
	if err = json.Unmarshal(proof.Window[0].Header, &first); err != nil {
		t.Fatal(err)
	}
	if err = json.Unmarshal(proof.Window[len(proof.Window)-1].Header, &last); err != nil {
		t.Fatal(err)
	}
	if first.Number == last.Number {
		t.Fatal("fixture needs distinct first and last execution blocks")
	}
	coverage, err := VerifySAEExecutionProof(ctx, first, proof, limits)
	if err != nil {
		t.Fatal(err)
	}
	pinned, err := blockReference(f.chain.Key, last)
	if err != nil {
		t.Fatal(err)
	}
	opening := &ChainBlockBodyProof{Block: first, observedSettlement: []domain.BlockRef{pinned}}
	for _, invalid := range []*ChainBlockBodyProof{nil, opening} {
		if err = bindSAEWindowEndBody(&last, opening, invalid); err == nil || err.Error() != "SAE_SETTLEMENT_TERMINAL_BODY" {
			t.Fatalf("accepted missing or foreign window-end body: %v", err)
		}
	}
	if err = bindSAEWindowEndBody(&last, opening, coverage.saeWindowEndBody); err != nil {
		t.Fatal(err)
	}
	if last.NativeBodyProof.Block.Hash != pinned.Hash || last.NativeBodyProof.observedSettlement[0] != pinned {
		t.Fatal("lost the terminal body or the opening session's branch pins")
	}
}
func TestNormalNativeBudgetCannotResetBetweenBodyReceiptsAndFinalAnchor(t *testing.T) {
	f := newNormalNativeFixture(t, "arbitrum")
	a := f.adapter(t)
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "baseline")
	b, err := a.Block(ctx, f.target.Number)
	if err != nil {
		t.Fatal(err)
	}
	bodyCost := b.NativeBodyProof.ProofBytesUsed
	b, _, err = a.ReadQualifiedReceipts(ctx, b, true)
	if err != nil {
		t.Fatal(err)
	}
	if b.nativeSession.remaining != a.Chain.NativeProof.MaxBytes-bodyCost-b.NativeCoverage.ProofBytesUsed {
		t.Fatal("native stages did not share an outer budget")
	}
	// Leave enough for the complete initial body but insufficient for receipts.
	limits := *a.Chain.NativeProof
	limits.MaxBytes = bodyCost + 1
	a.Chain.NativeProof = &limits
	called := false
	a.OnComplete = func(context.Context, RawBlock, []Receipt) error { called = true; return nil }
	if _, _, _, err = a.ReadComplete(ctx, f.target.Number); err == nil || called {
		t.Fatal("native budget reset at receipt boundary", err, called)
	}
	b.nativeSession.remaining = 1
	if err = a.RecheckQualifiedBlock(ctx, b); err == nil {
		t.Fatal("final anchor bypassed the outer native budget")
	}
}

func TestNativeArchivedProofRechecksSuccessorCanonicality(t *testing.T) {
	f := newNormalNativeFixture(t, "avalanche-current")
	a := f.adapter(t)
	ctx := context.WithValue(context.Background(), nativeDutyKey{}, "replay")
	b, err := a.Block(ctx, f.target.Number)
	if err != nil {
		t.Fatal(err)
	}
	b, _, err = a.ReadQualifiedReceipts(ctx, b, false)
	if err != nil {
		t.Fatal(err)
	}
	evidence := b.NativeCoverage.Evidence
	f.corruptSettling.Store(true)
	current, err := a.Block(ctx, f.target.Number)
	if err != nil {
		t.Fatal(err)
	}
	if err = a.RecheckNativeReceiptEvidence(ctx, current, *evidence); err == nil {
		t.Fatal("archived successor accepted after only the execution target was reanchored")
	}
}

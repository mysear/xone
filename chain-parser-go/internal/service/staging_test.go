package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/http/httptest"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

type stageReader struct {
	initial    domain.Snapshot
	beforeRead func(context.Context, uint64) error
}

func (r stageReader) ReadComplete(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error) {
	h, _ := strconv.ParseUint(strings.TrimPrefix(tag, "0x"), 16, 64)
	if r.beforeRead != nil {
		if err := r.beforeRead(ctx, h); err != nil {
			return domain.BlockRef{}, nil, nil, err
		}
	} else if h == r.initial.Reference.Block.Number+1 {
		select {
		case <-time.After(25 * time.Millisecond):
		case <-ctx.Done():
			return domain.BlockRef{}, nil, nil, ctx.Err()
		}
	}
	b := r.initial.Reference.Block
	b.Number = h
	b.Hash = fmt.Sprintf("0x%064x", h+1000)
	b.ParentHash = fmt.Sprintf("0x%064x", h-1+1000)
	b.TimestampMS += (h - r.initial.Reference.Block.Number) * 1000
	if h == r.initial.Reference.Block.Number+1 {
		b.ParentHash = r.initial.Reference.Block.Hash
	}
	return b, r.initial.Pools, nil, nil
}

type pancakeStageReader struct{ stageReader }

func (r pancakeStageReader) ReadComplete(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error) {
	block, pools, _, err := r.stageReader.ReadComplete(ctx, tag)
	if err != nil {
		return block, pools, nil, err
	}
	p := pools[0]
	swap := domain.SwapFact{EventID: domain.SwapEventID(block, 1, 2), TxHash: fmt.Sprintf("0x%064x", block.Number), TxIndex: 1, LogIndex: 2,
		PoolID: p.PoolID, Token0: p.Token0, Token1: p.Token1, Amount0In: "10", Amount1In: "0", Amount0Out: "0", Amount1Out: "8"}
	return block, pools, []domain.SwapFact{swap}, nil
}
func TestNormalServiceStagingCommitsCompleteBlocksInOrder(t *testing.T) {
	s, ch, _, _ := forkService(t)
	initial, ok := s.stores[ch.Key].Current()
	if !ok {
		t.Fatal("baseline")
	}
	archive, e := ingest.OpenArchive(filepath.Join(t.TempDir(), "staging"), ingest.ArchiveLimits{MaxBytes: 10 * 1024 * 1024, MaxRecords: 100, MaxRecordBytes: 1024 * 1024})
	if e != nil {
		t.Fatal(e)
	}
	s.rawSources = map[string]*rawRecorder{ch.Key: newRawRecorder(ch.Key, archive)}
	ch.BlockStageWorkers = 4
	start := initial.Reference.Block.Number
	laterReads := make(chan struct{}, 3)
	reader := stageReader{initial: initial, beforeRead: func(ctx context.Context, height uint64) error {
		if height > start+1 && height <= start+4 {
			laterReads <- struct{}{}
		}
		if height == start+1 {
			for i := 0; i < 3; i++ {
				select {
				case <-laterReads:
				case <-ctx.Done():
					return ctx.Err()
				}
			}
		}
		return nil
	}}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if e = s.syncStaged(ctx, ch, initial, start+5, reader); e != nil {
		t.Fatal(e)
	}
	got, ok := s.stores[ch.Key].Current()
	if !ok || got.Reference.Block.Number != start+5 || got.Reference.JournalSeq != initial.Reference.JournalSeq+5 {
		t.Fatal("not completely committed", got.Reference)
	}
}

func TestStagedBlockOnAnotherBranchCannotPublishBeforeObservedHead(t *testing.T) {
	s, ch, initial, _ := forkService(t)
	archive, err := ingest.OpenArchive(filepath.Join(t.TempDir(), "staging"), ingest.ArchiveLimits{
		MaxBytes: 10 * 1024 * 1024, MaxRecords: 100, MaxRecordBytes: 1024 * 1024,
	})
	if err != nil {
		t.Fatal(err)
	}
	s.rawSources = map[string]*rawRecorder{ch.Key: newRawRecorder(ch.Key, archive)}
	ch.BlockStageWorkers = 2
	reader := stageReader{initial: initial, beforeRead: func(context.Context, uint64) error { return nil }}
	base := initial.Reference.Block
	first := domain.BlockRef{ChainKey: base.ChainKey, Number: base.Number + 1,
		Hash: fmt.Sprintf("0x%064x", 9001), ParentHash: base.Hash, TimestampMS: base.TimestampMS}
	head := domain.BlockRef{ChainKey: base.ChainKey, Number: base.Number + 2,
		Hash: fmt.Sprintf("0x%064x", 9002), ParentHash: first.Hash, TimestampMS: first.TimestampMS}
	tail := map[uint64]domain.BlockRef{first.Number: first, head.Number: head}
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	err = s.syncStagedRuntime(ctx, ch, initial, head.Number, reader, evm.TailHeaderReader{}, nil, tail)
	if !errors.Is(err, errObservedHeadChanged) {
		t.Fatal("unrelated staged block was not rejected", err)
	}
	got, ready := s.stores[ch.Key].Current()
	records, err := s.stores[ch.Key].Records(initial.Reference.JournalSeq, 2)
	if !ready || got.Reference != initial.Reference || err != nil || len(records) != 0 {
		t.Fatal("a block outside the observed ancestry changed owner state", got.Reference, records, err)
	}
}

func TestStagedCommitRechecksTheBlockAfterEarlierHeightCommits(t *testing.T) {
	for _, tc := range []struct {
		name   string
		backup bool
	}{
		{name: "another-source-still-matches", backup: true},
		{name: "staged-branch-no-longer-available"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s, ch, initial, _ := forkService(t)
			archive, err := ingest.OpenArchive(filepath.Join(t.TempDir(), "staging"), ingest.ArchiveLimits{
				MaxBytes: 8 << 20, MaxRecords: 10, MaxRecordBytes: 1 << 20,
			})
			if err != nil {
				t.Fatal(err)
			}
			s.rawSources = map[string]*rawRecorder{ch.Key: newRawRecorder(ch.Key, archive)}
			ch.BlockStageWorkers = 2
			base := initial.Reference.Block
			timestamp := (base.TimestampMS/1000 + 1) * 1000
			first := domain.BlockRef{ChainKey: ch.Key, Number: base.Number + 1,
				Hash: fmt.Sprintf("0x%064x", 8001), ParentHash: base.Hash, TimestampMS: timestamp}
			second := domain.BlockRef{ChainKey: ch.Key, Number: first.Number + 1,
				Hash: fmt.Sprintf("0x%064x", 8002), ParentHash: first.Hash, TimestampMS: timestamp}
			tail := map[uint64]domain.BlockRef{first.Number: first, second.Number: second}
			startedSecond := make(chan struct{})
			reader := budgetRawReader(func(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error) {
				height, err := strconv.ParseUint(strings.TrimPrefix(tag, "0x"), 16, 64)
				if err != nil {
					return domain.BlockRef{}, nil, nil, err
				}
				if height == second.Number {
					close(startedSecond)
				} else {
					select {
					case <-startedSecond:
					case <-ctx.Done():
						return domain.BlockRef{}, nil, nil, ctx.Err()
					}
				}
				return tail[height], initial.Pools, nil, nil
			})
			server := func(replaced bool) string {
				httpServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
					var call struct {
						Method string
						Params []json.RawMessage
					}
					var tag string
					if err := json.NewDecoder(req.Body).Decode(&call); err != nil || call.Method != "eth_getBlockByNumber" ||
						len(call.Params) != 2 || string(call.Params[1]) != "false" || json.Unmarshal(call.Params[0], &tag) != nil {
						t.Error("expected a numbered header request", call)
						w.WriteHeader(http.StatusBadRequest)
						return
					}
					height, _ := strconv.ParseUint(strings.TrimPrefix(tag, "0x"), 16, 64)
					ref := tail[height]
					if height == second.Number {
						current, _ := s.stores[ch.Key].Current()
						if current.Reference.Block != first {
							t.Error("second header checked before first commit", current.Reference.Block)
						}
						if replaced {
							ref.Hash = fmt.Sprintf("0x%064x", 9002)
						}
					}
					_ = json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": 1, "result": map[string]any{
						"number": tag, "hash": ref.Hash, "parentHash": ref.ParentHash,
						"timestamp": fmt.Sprintf("0x%x", ref.TimestampMS/1000), "transactions": []string{},
					}})
				}))
				t.Cleanup(httpServer.Close)
				return httpServer.URL
			}
			urls := []string{server(true)}
			if tc.backup {
				urls = append(urls, server(false))
			}
			headers := evm.TailHeaderReader{Adapter: &evm.Adapter{
				Chain: config.Chain{Key: ch.Key}, Client: rpc.New(urls, time.Second, 1<<20),
			}}
			ctx, cancel := context.WithTimeout(t.Context(), 5*time.Second)
			defer cancel()
			err = s.syncStagedRuntime(ctx, ch, initial, second.Number, reader, headers, nil, tail)
			current, ready := s.stores[ch.Key].Current()
			if tc.backup {
				if err != nil || !ready || current.Reference.Block != second {
					t.Fatal("matching backup did not qualify the staged block", current.Reference.Block, err)
				}
			} else if !errors.Is(err, errObservedHeadChanged) || !ready || current.Reference.Block != first {
				t.Fatal("unqualified staged block crossed the commit barrier", current.Reference.Block, err)
			}
			letters, err := archive.DeadLetters()
			if err != nil || (tc.backup && len(letters) != 0) ||
				(!tc.backup && (len(letters) != 1 || letters[0].Code != "COMMIT_PRECONDITION" || letters[0].Raw.Owner.Height != second.Number)) {
				t.Fatal("unexpected retained failure evidence", letters, err)
			}
		})
	}
}

func TestNativeBNBStagedFactsReachDurableHTTPJournal(t *testing.T) {
	ctx := context.Background()
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	chain := &cfg.Config.Chains[0]
	chain.Key = "evm:56"
	chain.Genesis = "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b"
	chain.BlockIntegrity = evm.ChainNativeCommitmentsV2
	chain.NativeProof = &config.NativeProofConfig{MaxBytes: 8 << 20, MaxHeaders: 64, MaxWindowBlocks: 16, MaxTransactions: 4096, MaxLookahead: 32}
	chain.Pools = []config.PoolConfig{{ID: "0x" + strings.Repeat("10", 20), Protocol: "pancake-v2",
		Token0: "0x" + strings.Repeat("20", 20), Token1: "0x" + strings.Repeat("30", 20), FeeNumerator: 25, FeeDenominator: 10000,
		V2: &config.V2PoolConfig{ExpectedFactory: "0x" + strings.Repeat("11", 20), ExpectedCodeSHA256: strings.Repeat("ab", 32)}}}
	source := testSnapshotSource(t)
	s, err := NewWithSource(cfg, func(ctx context.Context, ch config.Chain) (domain.Snapshot, error) {
		snapshot, err := source(ctx, ch)
		if err != nil {
			return snapshot, err
		}
		snapshot.Pools = snapshot.Pools[:1]
		p := &snapshot.Pools[0]
		admitted := ch.Pools[0]
		p.PoolID, p.Token0, p.Token1 = admitted.ID, admitted.Token0, admitted.Token1
		p.Protocol, p.ChainKey, p.AdapterVersion = admitted.Protocol, ch.Key, "pancake-v2/core-1"
		p.FeeNumerator, p.FeeDenominator = admitted.FeeNumerator, admitted.FeeDenominator
		p.V2 = &domain.V2State{Factory: admitted.V2.ExpectedFactory, CodeSHA256: admitted.V2.ExpectedCodeSHA256}
		snapshot.Reference.Block.ChainKey = ch.Key
		snapshot.Reference.AdapterSetHash, _ = domain.Hash([]string{p.AdapterVersion})
		snapshot.Reference.ScopeHash, _ = domain.ScopeHash(snapshot.Pools)
		return snapshot, nil
	})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	if err := s.Start(ctx); err != nil {
		t.Fatal(err)
	}
	initial, ready := s.stores[chain.Key].Current()
	if !ready {
		t.Fatal("missing baseline")
	}
	archive, err := ingest.OpenArchive(filepath.Join(t.TempDir(), "staging"), ingest.ArchiveLimits{MaxBytes: 8 << 20, MaxRecords: 10, MaxRecordBytes: 1 << 20})
	if err != nil {
		t.Fatal(err)
	}
	s.rawSources[chain.Key] = newRawRecorder(chain.Key, archive)
	reader := pancakeStageReader{stageReader{initial: initial}}
	if err = s.syncStaged(ctx, *chain, initial, initial.Reference.Block.Number+2, reader); err != nil {
		t.Fatal(err)
	}
	response := httptest.NewRecorder()
	s.Handler().ServeHTTP(response, httptest.NewRequest("GET", "/internal/chains/evm:56/journal?after=0", nil))
	var records []domain.Record
	if response.Code != 200 || json.Unmarshal(response.Body.Bytes(), &records) != nil || len(records) != 3 || records[0].NormalizedFacts != nil {
		t.Fatal(response.Code, response.Body.String())
	}
	for _, row := range records[1:] {
		facts := row.NormalizedFacts
		if facts == nil || facts.DecoderVersion != domain.NativeBNBV2SwapDecoder || facts.RevertedBlocks == nil || len(facts.Blocks) != 1 ||
			len(facts.Blocks[0].Swaps) != 1 || facts.Blocks[0].Block != row.Reference.Block ||
			facts.Blocks[0].Swaps[0].EventID != domain.SwapEventID(row.Reference.Block, 1, 2) {
			t.Fatal(row)
		}
	}
	staged, err := archive.RawRecords()
	if err != nil || len(staged) != 2 {
		t.Fatal(staged, err)
	}
	for _, record := range staged {
		if record.Raw.Owner.ProviderID != rawStagedSwapProvider {
			t.Fatal("new facts share the legacy raw identity", record.Raw.Owner.ProviderID)
		}
	}
}

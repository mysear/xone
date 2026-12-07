package service

import (
	"context"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/reducer"
)

func TestHistorySwapsRequiresMatchingBlockAndRevisionForPagination(t *testing.T) {
	ctx := context.Background()
	store, err := reducer.Open(t.TempDir(), "chain-parser-go", 1, 128)
	if err != nil {
		t.Fatal(err)
	}
	defer store.Close()
	batch := runtimeHistoryBatch(1)
	block := &batch.Blocks[0]
	queue, err := store.OpenHistoryQueue(reducer.HistoryQueueOptions{
		Chain: block.Block.ChainKey, DatasetID: strings.Repeat("ed", 32),
	})
	if err != nil {
		t.Fatal(err)
	}
	if err = queue.Enqueue(ctx, []domain.Gap{{From: 1, To: 1}}); err != nil {
		t.Fatal(err)
	}
	claim, err := queue.Claim(ctx, time.Now())
	if err != nil {
		t.Fatal(err)
	}
	pool := "0x" + strings.Repeat("01", 20)
	other := "0x" + strings.Repeat("02", 20)
	for index, poolID := range []string{pool, other, pool} {
		log := uint64(index)
		block.Swaps = append(block.Swaps, domain.SwapFact{
			EventID: domain.SwapEventID(block.Block, 0, log), TxHash: block.Block.Hash,
			LogIndex: log, PoolID: poolID, Token0: "a", Token1: "b",
			Amount0In: "4", Amount1In: "0", Amount0Out: "0", Amount1Out: "3",
		})
	}
	if err = queue.Complete(ctx, claim, batch, nil); err != nil {
		t.Fatal(err)
	}
	chain := block.Block.ChainKey
	s := &Service{
		cfg:    &config.Snapshot{Token: "history-token"},
		stores: map[string]*reducer.Store{chain: store},
		historyRuntime: map[string]*HistoryRuntime{
			chain: {options: HistoryRuntimeOptions{Queue: queue}},
		},
	}
	handler := s.Handler()
	query := url.Values{"height": {"1"}, "limit": {"1"}, "pool_id": {pool}}
	read := func(token string) *httptest.ResponseRecorder {
		req := httptest.NewRequest(http.MethodGet, "/internal/chains/"+chain+"/history/swaps?"+query.Encode(), nil)
		req.Header.Set("Authorization", "Bearer "+token)
		response := httptest.NewRecorder()
		handler.ServeHTTP(response, req)
		return response
	}
	if response := read("incorrect"); response.Code != http.StatusUnauthorized {
		t.Fatal(response.Code, response.Body)
	}
	decode := func(response *httptest.ResponseRecorder) historyEventPage[domain.SwapFact] {
		t.Helper()
		var page historyEventPage[domain.SwapFact]
		if response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &page) != nil {
			t.Fatal(response.Code, response.Body)
		}
		return page
	}
	first := decode(read("history-token"))
	if first.Block != block.Block || first.Decoder != batch.DecoderVersion || first.PoolID != pool ||
		len(first.Events) != 1 || first.Events[0].LogIndex != 0 || first.NextAfterLog == nil || *first.NextAfterLog != 0 {
		t.Fatal(first)
	}
	query.Set("after_log_index", "0")
	if response := read("history-token"); response.Code != http.StatusBadRequest {
		t.Fatal(response.Code, response.Body)
	}
	query.Set("dataset_id", first.DatasetID)
	query.Set("revision", first.Revision)
	query.Set("block_hash", first.Block.Hash)
	second := decode(read("history-token"))
	if len(second.Events) != 1 || second.Events[0].LogIndex != 2 || second.NextAfterLog != nil {
		t.Fatal(second)
	}
	query.Set("revision", strings.Repeat("ab", 32))
	if response := read("history-token"); response.Code != http.StatusConflict {
		t.Fatal(response.Code, response.Body)
	}
}

package service

import (
	"errors"
	"net/http"
	"sort"
	"strconv"
	"strings"

	"github.com/cockroachdb/pebble"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/reducer"
)

type historyEventPage[T any] struct {
	DatasetID    string          `json:"dataset_id"`
	Revision     string          `json:"revision"`
	Decoder      string          `json:"decoder_version"`
	Block        domain.BlockRef `json:"block"`
	PoolID       string          `json:"pool_id,omitempty"`
	Events       []T             `json:"events"`
	NextAfterLog *uint64         `json:"next_after_log_index,omitempty"`
}

type liquidityHistoryPage struct {
	historyEventPage[domain.LiquidityFact]
	LiquidityDecoded bool `json:"liquidity_decoded"`
}

type historyEventRequest struct {
	view  reducer.HistoryFactView
	pool  string
	limit int
	after *uint64
}

func (s *Service) readHistoryEventRequest(w http.ResponseWriter, r *http.Request, write func(http.ResponseWriter, int, any)) *historyEventRequest {
	w.Header().Set("Cache-Control", "no-store")
	key := r.PathValue("chain")
	if s.stores[key] == nil {
		write(w, http.StatusNotFound, map[string]string{"error": "UNKNOWN_CHAIN"})
		return nil
	}
	query := r.URL.Query()
	height, err := strconv.ParseUint(query.Get("height"), 10, 64)
	poolID := query.Get("pool_id")
	if err != nil || (poolID != "" && domain.ValidateEVMAddress(poolID) != nil && !domain.ValidSingletonHistoryPoolID(poolID)) {
		write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_POSITION"})
		return nil
	}
	limit := uint64(100)
	if raw := query.Get("limit"); raw != "" {
		limit, err = strconv.ParseUint(raw, 10, 16)
		if err != nil || limit == 0 || limit > 200 {
			write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_LIMIT"})
			return nil
		}
	}
	dataset, revision, hash := query.Get("dataset_id"), query.Get("revision"), query.Get("block_hash")
	pinned := dataset != "" && revision != "" && hash != ""
	if !pinned && (dataset != "" || revision != "" || hash != "" || query.Has("after_log_index")) {
		write(w, http.StatusBadRequest, map[string]string{"error": "HISTORY_CURSOR_REQUIRES_BLOCK_AND_REVISION"})
		return nil
	}
	var after *uint64
	if query.Has("after_log_index") {
		index, err := strconv.ParseUint(query.Get("after_log_index"), 10, 64)
		if err != nil {
			write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_CURSOR"})
			return nil
		}
		after = &index
	}
	s.historyMu.Lock()
	runtime := s.historyRuntime[key]
	s.historyMu.Unlock()
	if runtime == nil || runtime.options.Queue == nil {
		write(w, http.StatusServiceUnavailable, map[string]string{"error": "HISTORY_UNAVAILABLE"})
		return nil
	}
	var view reducer.HistoryFactView
	if pinned {
		view, err = runtime.options.Queue.CurrentFactsForRevision(r.Context(), height, dataset, revision)
	} else {
		view, err = runtime.options.Queue.CurrentFacts(r.Context(), height)
	}
	switch {
	case errors.Is(err, reducer.ErrHistoryRevision), errors.Is(err, reducer.ErrHistoryDataset):
		write(w, http.StatusConflict, map[string]string{"error": "HISTORY_REVISION_CHANGED"})
		return nil
	case errors.Is(err, pebble.ErrNotFound):
		write(w, http.StatusNotFound, map[string]string{"error": "HISTORY_BLOCK_NOT_INDEXED"})
		return nil
	case err != nil:
		write(w, http.StatusServiceUnavailable, map[string]string{"error": "HISTORY_READ_FAILED"})
		return nil
	}
	blocks := view.Facts.Blocks
	if len(blocks) != 1 || blocks[0].Block.ChainKey != key || blocks[0].Block.Number != height {
		write(w, http.StatusInternalServerError, map[string]string{"error": "HISTORY_BLOCK_IDENTITY"})
		return nil
	}
	block := blocks[0]
	if pinned && hash != block.Block.Hash {
		write(w, http.StatusConflict, map[string]string{"error": "HISTORY_BLOCK_CHANGED"})
		return nil
	}
	return &historyEventRequest{view: view, pool: poolID, limit: int(limit), after: after}
}

func selectHistoryEvents[T any](request *historyEventRequest, events []T, location func(T) (uint64, string)) historyEventPage[T] {
	page := historyEventPage[T]{
		DatasetID: request.view.DatasetID, Revision: request.view.Revision, Decoder: request.view.Facts.DecoderVersion,
		Block: request.view.Facts.Blocks[0].Block, PoolID: request.pool, Events: []T{},
	}
	start := 0
	if request.after != nil {
		start = sort.Search(len(events), func(i int) bool {
			index, _ := location(events[i])
			return index > *request.after
		})
	}
	var last uint64
	for _, event := range events[start:] {
		index, pool := location(event)
		if request.pool != "" && pool != request.pool {
			continue
		}
		if len(page.Events) == request.limit {
			page.NextAfterLog = &last
			break
		}
		page.Events = append(page.Events, event)
		last = index
	}
	return page
}

func (s *Service) historyLiquidity(w http.ResponseWriter, r *http.Request, write func(http.ResponseWriter, int, any)) {
	request := s.readHistoryEventRequest(w, r, write)
	if request == nil {
		return
	}
	decoder, v4, infinity := domain.SplitSingletonHistoryDecoder(request.view.Facts.DecoderVersion)
	decoder, _, initialization := domain.SplitConcentratedStateDecoder(decoder)
	decoder, clLiquidity := strings.CutSuffix(decoder, domain.CLLiquidityDecoderSuffix)
	decoder, pairLiquidity := strings.CutSuffix(decoder, domain.PairLiquidityDecoderSuffix)
	page := liquidityHistoryPage{
		historyEventPage: selectHistoryEvents(request, request.view.Facts.Blocks[0].Liquidity, func(event domain.LiquidityFact) (uint64, string) {
			return event.LogIndex, event.PoolID
		}),
		LiquidityDecoded: initialization || clLiquidity || pairLiquidity || strings.HasSuffix(decoder, domain.TridentLiquidityDecoderSuffix) ||
			(v4 != 0 || infinity) && (request.pool == "" || domain.ValidSingletonHistoryPoolID(request.pool)),
	}
	write(w, http.StatusOK, page)
}

func (s *Service) historySwaps(w http.ResponseWriter, r *http.Request, write func(http.ResponseWriter, int, any)) {
	request := s.readHistoryEventRequest(w, r, write)
	if request == nil {
		return
	}
	page := selectHistoryEvents(request, request.view.Facts.Blocks[0].Swaps, func(event domain.SwapFact) (uint64, string) {
		return event.LogIndex, event.PoolID
	})
	write(w, http.StatusOK, page)
}

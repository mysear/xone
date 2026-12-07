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

type liquidityHistoryPage struct {
	DatasetID        string                 `json:"dataset_id"`
	Revision         string                 `json:"revision"`
	Decoder          string                 `json:"decoder_version"`
	Block            domain.BlockRef        `json:"block"`
	PoolID           string                 `json:"pool_id,omitempty"`
	LiquidityDecoded bool                   `json:"liquidity_decoded"`
	Events           []domain.LiquidityFact `json:"events"`
	NextAfterLog     *uint64                `json:"next_after_log_index,omitempty"`
}

func (s *Service) historyLiquidity(w http.ResponseWriter, r *http.Request, write func(http.ResponseWriter, int, any)) {
	w.Header().Set("Cache-Control", "no-store")
	key := r.PathValue("chain")
	if s.stores[key] == nil {
		write(w, http.StatusNotFound, map[string]string{"error": "UNKNOWN_CHAIN"})
		return
	}
	query := r.URL.Query()
	height, err := strconv.ParseUint(query.Get("height"), 10, 64)
	poolID := query.Get("pool_id")
	if err != nil || (poolID != "" && domain.ValidateEVMAddress(poolID) != nil && !domain.ValidSingletonHistoryPoolID(poolID)) {
		write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_POSITION"})
		return
	}
	limit := uint64(100)
	if raw := query.Get("limit"); raw != "" {
		limit, err = strconv.ParseUint(raw, 10, 16)
		if err != nil || limit == 0 || limit > 200 {
			write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_LIMIT"})
			return
		}
	}
	dataset, revision, hash := query.Get("dataset_id"), query.Get("revision"), query.Get("block_hash")
	pinned := dataset != "" && revision != "" && hash != ""
	if !pinned && (dataset != "" || revision != "" || hash != "" || query.Has("after_log_index")) {
		write(w, http.StatusBadRequest, map[string]string{"error": "HISTORY_CURSOR_REQUIRES_BLOCK_AND_REVISION"})
		return
	}
	var after uint64
	hasAfter := query.Has("after_log_index")
	if hasAfter {
		after, err = strconv.ParseUint(query.Get("after_log_index"), 10, 64)
		if err != nil {
			write(w, http.StatusBadRequest, map[string]string{"error": "INVALID_HISTORY_CURSOR"})
			return
		}
	}
	s.historyMu.Lock()
	runtime := s.historyRuntime[key]
	s.historyMu.Unlock()
	if runtime == nil || runtime.options.Queue == nil {
		write(w, http.StatusServiceUnavailable, map[string]string{"error": "HISTORY_UNAVAILABLE"})
		return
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
		return
	case errors.Is(err, pebble.ErrNotFound):
		write(w, http.StatusNotFound, map[string]string{"error": "HISTORY_BLOCK_NOT_INDEXED"})
		return
	case err != nil:
		write(w, http.StatusServiceUnavailable, map[string]string{"error": "HISTORY_READ_FAILED"})
		return
	}
	blocks := view.Facts.Blocks
	if len(blocks) != 1 || blocks[0].Block.ChainKey != key || blocks[0].Block.Number != height {
		write(w, http.StatusInternalServerError, map[string]string{"error": "HISTORY_BLOCK_IDENTITY"})
		return
	}
	block := blocks[0]
	if pinned && hash != block.Block.Hash {
		write(w, http.StatusConflict, map[string]string{"error": "HISTORY_BLOCK_CHANGED"})
		return
	}
	decoder, v4, infinity := domain.SplitSingletonHistoryDecoder(view.Facts.DecoderVersion)
	decoder, _, initialization := domain.SplitConcentratedStateDecoder(decoder)
	decoder, clLiquidity := strings.CutSuffix(decoder, domain.CLLiquidityDecoderSuffix)
	decoder, pairLiquidity := strings.CutSuffix(decoder, domain.PairLiquidityDecoderSuffix)
	page := liquidityHistoryPage{
		DatasetID: view.DatasetID, Revision: view.Revision, Decoder: view.Facts.DecoderVersion,
		Block: block.Block, PoolID: poolID, Events: []domain.LiquidityFact{},
		LiquidityDecoded: initialization || clLiquidity || pairLiquidity || strings.HasSuffix(decoder, domain.TridentLiquidityDecoderSuffix) ||
			(v4 != 0 || infinity) && (poolID == "" || domain.ValidSingletonHistoryPoolID(poolID)),
	}
	start := 0
	if hasAfter {
		start = sort.Search(len(block.Liquidity), func(i int) bool { return block.Liquidity[i].LogIndex > after })
	}
	for _, event := range block.Liquidity[start:] {
		if poolID != "" && event.PoolID != poolID {
			continue
		}
		if uint64(len(page.Events)) == limit {
			next := page.Events[len(page.Events)-1].LogIndex
			page.NextAfterLog = &next
			break
		}
		page.Events = append(page.Events, event)
	}
	write(w, http.StatusOK, page)
}

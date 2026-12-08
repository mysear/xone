package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

func TestHistoryReplayOwnerBindsFactoryProjection(t *testing.T) {
	block := domain.BlockRef{ChainKey: "evm:1", Number: 10}
	evidence := evm.NativeHistoryEvidence{
		ScopeDatasetID: "original-scope",
		Facts:          domain.FactBatch{Blocks: []domain.FactBlock{{Block: block}}},
		Candidates:     []ingest.FactoryCandidate{{Pool: "pool", Version: "uniswap-v2", Factory: "factory"}},
	}
	facts, err := domain.Hash(evidence.Facts)
	if err != nil {
		t.Fatal(err)
	}
	catalog, err := domain.Hash(historyCandidateProjection(evidence.Candidates))
	if err != nil {
		t.Fatal(err)
	}
	owner := reducer.HistoryRawReceipt{
		Block: block, DatasetID: evidence.ScopeDatasetID, FactsDigest: facts, CatalogDigest: catalog,
	}
	if err = validateHistoryReplayOwner(owner, evidence); err != nil {
		t.Fatal(err)
	}
	evidence.Candidates[0].Factory = "other-factory"
	if err = validateHistoryReplayOwner(owner, evidence); err == nil {
		t.Fatal("changed factory projection matched the original receipt")
	}
	evidence.Candidates = nil
	owner.CatalogDigest, err = domain.Hash([]reducer.HistoryCandidate(nil))
	if err != nil {
		t.Fatal(err)
	}
	if err = validateHistoryReplayOwner(owner, evidence); err != nil {
		t.Fatal("legacy empty catalog could not be replayed", err)
	}
}

func TestNativeHistoryActualPublicOwnedArchiveAndReplay(t *testing.T) {
	f := nativeServicePublicFixture(t, "avalanche-current")
	r := nativeServiceCatalog(t, f)
	h := &historyPublicSource{adapter: evm.Adapter{Client: f.client, Chain: f.chain}, recorder: newRawRecorder(f.chain.Key, r.options.Archive), maxBytes: 16 << 20}
	h.installNativeHistoryEvidence()
	group := &rawCapture{ID: "native-history-public", Chain: f.chain.Key, Max: 64, Kind: "history"}
	ctx := context.WithValue(context.Background(), rawCaptureKey{}, group)
	f.client.SetRecorder(h.record)
	height := f.height(t)
	batch, _, err := h.read(ctx, height)
	if err != nil {
		t.Fatal(err)
	}
	if len(batch.Blocks) != 1 || batch.Blocks[0].Block.Hash != f.block.Hash {
		t.Fatal("history exact height changed", batch)
	}
	var proof ingest.RawRef
	for _, pin := range group.Pins {
		if pin.Raw.Owner.ProviderID == "native-history-proof/v2" {
			proof = pin.Raw
		}
	}
	if proof.ID == "" {
		t.Fatal("native successor proof not owned by current capture")
	}
	restored, _, err := ReplayNativeHistoryEvidence(ctx, r.options.Archive, proof, f.chain)
	if err != nil {
		t.Fatal(err)
	}
	if len(restored.Blocks) != 1 || restored.Blocks[0].Block != batch.Blocks[0].Block {
		t.Fatal("history replay changed block")
	}
	raw, err := r.options.Archive.Read(proof)
	if err != nil {
		t.Fatal(err)
	}
	var envelope nativeHistoryArchive
	if err = json.Unmarshal(raw, &envelope); err != nil {
		t.Fatal(err)
	}
	if envelope.Kind != "native-history-proof/v2" || envelope.Evidence.NativeSemanticsID == "" || envelope.Evidence.Evidence.SAE == nil {
		t.Fatal("native proof mislabelled as RPC response")
	}
	if h.adapter.OnHistoryEvidence == nil {
		t.Fatal("source hook absent")
	}
	misbound := envelope.Evidence
	misbound.Facts.Blocks = append(misbound.Facts.Blocks[:0:0], misbound.Facts.Blocks...)
	misbound.Facts.Blocks[0].Block.Number++
	rejectedGroup := &rawCapture{ID: "misbound-facts", Chain: f.chain.Key, Max: 2, Kind: "history"}
	rejectedContext := context.WithValue(context.Background(), rawCaptureKey{}, rejectedGroup)
	if err = h.adapter.OnHistoryEvidence(rejectedContext, misbound); err == nil || len(rejectedGroup.Pins) != 0 {
		t.Fatalf("misbound facts reached the archive: %v", err)
	}
	duplicate := append([]byte(`{"source_kind":"native-history-proof/v2",`), raw[1:]...)
	duplicateRef, err := r.options.Archive.Put(ingest.Owner{Chain: f.chain.Key, Height: height, Hash: rawDigest(duplicate), ProviderID: evm.NativeHistoryArchiveKind}, duplicate)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err = ReplayNativeHistoryEvidence(ctx, r.options.Archive, duplicateRef, f.chain); err == nil || err.Error() != "RECEIPT_JSON_DUPLICATE_FIELD" {
		t.Fatalf("duplicate archive fields were accepted: %v", err)
	}
	// No capture owner, sealed capture, wrong chain and exhausted pin budget must
	// backpressure before publishing facts, even when network bytes are valid.
	for _, g := range []*rawCapture{nil, {ID: "sealed", Chain: f.chain.Key, Max: 1, Sealed: true}, {ID: "wrong", Chain: "evm:1", Max: 1}, {ID: "full", Chain: f.chain.Key, Max: 0}} {
		rejected := context.Background()
		if g != nil {
			rejected = context.WithValue(rejected, rawCaptureKey{}, g)
		}
		h.remaining = h.maxBytes
		if err = h.adapter.OnHistoryEvidence(rejected, envelope.Evidence); err == nil {
			t.Fatal("unowned native history artifact accepted")
		}
	}
	changed := f.chain
	changed.Pools = []config.PoolConfig{{ID: "0x28c96a719edc7c1ba3fb1bafcadf470ace9dfd75", Protocol: "uniswap-v2"}}
	if _, _, err = ReplayNativeHistoryEvidence(ctx, r.options.Archive, proof, changed); err == nil {
		t.Fatal("history proof replayed under another closed scope")
	}
	envelope.Evidence.Evidence.SAE.Headers = envelope.Evidence.Evidence.SAE.Headers[:1]
	invalid, _ := json.Marshal(envelope)
	altered, err := r.options.Archive.Put(ingest.Owner{Chain: f.chain.Key, Height: height, Hash: rawDigest(invalid), ProviderID: "native-history-proof/v2"}, invalid)
	if err != nil {
		t.Fatal(err)
	}
	if _, _, err = ReplayNativeHistoryEvidence(ctx, r.options.Archive, altered, f.chain); err == nil {
		t.Fatal("missing settling evidence replayed")
	}
	h.adapter.OnHistoryEvidence = func(context.Context, evm.NativeHistoryEvidence) error { return errors.New("sink unavailable") }
	h.remaining = h.maxBytes
	if _, _, err = h.read(ctx, height); err == nil {
		t.Fatal("history discarded sink failure")
	}
}

func TestNativeHistoryFallbackRetainsBothSourcesAndReplaysOffline(t *testing.T) {
	f := nativeServicePublicFixture(t, "ethereum-factory")
	peer := nativeServicePublicFixture(t, "ethereum-factory")
	// This block requires a fee parent and closing body reads for both witnesses.
	f.chain.NativeProof.MaxBytes = 64 << 20
	r := nativeServiceCatalog(t, f)
	client := rpc.New([]string{f.client.URLs[0], peer.client.URLs[0]}, 10*time.Second, 16<<20)
	h := &historyPublicSource{adapter: evm.Adapter{Client: client, Chain: f.chain}, recorder: newRawRecorder(f.chain.Key, r.options.Archive), maxBytes: 16 << 20}
	h.installNativeHistoryEvidence()
	client.SetHTTPRecorder(h.recordHTTP)
	f.rejectNextFullRead.Store(true)
	group := &rawCapture{ID: "native-history-fallback", Chain: f.chain.Key, Max: 64, Kind: "history"}
	ctx := context.WithValue(context.Background(), rawCaptureKey{}, group)
	batch, _, err := h.read(ctx, f.height(t))
	if err != nil {
		var witness *evm.NativeWitnessError
		if errors.As(err, &witness) {
			t.Fatalf("%s witness %d at %s: %v", witness.Phase, witness.WitnessIndex, witness.HeightTag, errors.Unwrap(witness))
		}
		t.Fatal(err)
	}
	var proof ingest.RawRef
	var failedSource string
	successSources := map[string]bool{}
	for _, pin := range group.Pins {
		if pin.Raw.Owner.ProviderID == "native-history-proof/v2" {
			proof = pin.Raw
			continue
		}
		encoded, err := r.options.Archive.Read(pin.Raw)
		if err != nil {
			t.Fatal(err)
		}
		var observation struct {
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
			Status int             `json:"http_status"`
		}
		if err := json.Unmarshal(encoded, &observation); err != nil {
			t.Fatal(err)
		}
		byNumber := observation.Method == "eth_getBlockByNumber" && string(observation.Params) == fmt.Sprintf(`[%q,true]`, f.block.Number)
		byHash := observation.Method == "eth_getBlockByHash" && string(observation.Params) == fmt.Sprintf(`[%q,true]`, f.block.Hash)
		if byNumber || byHash {
			if observation.Status == http.StatusServiceUnavailable {
				failedSource = pin.Raw.Owner.ProviderID
			} else if observation.Status == 0 {
				successSources[pin.Raw.Owner.ProviderID] = true
			}
		}
	}
	if proof.ID == "" || failedSource == "" || !successSources[failedSource] || len(successSources) < 2 {
		t.Fatalf("archive omitted the source failure, alternate proof, or recovered witness: failure=%q successes=%d", failedSource, len(successSources))
	}
	got, _, err := ReplayNativeHistoryEvidence(context.Background(), r.options.Archive, proof, f.chain)
	if err != nil || len(got.Blocks) != 1 || len(batch.Blocks) != 1 || got.Blocks[0].Block != batch.Blocks[0].Block {
		t.Fatalf("offline replay changed the recovered block: %v", err)
	}
}

func TestHistoryRawDeduplicationRespectsCaptureOwnership(t *testing.T) {
	f := nativeServicePublicFixture(t, "ethereum-factory")
	r := nativeServiceCatalog(t, f)
	h := &historyPublicSource{recorder: newRawRecorder(f.chain.Key, r.options.Archive), remaining: 4096}
	record := func(capture *rawCapture) error {
		ctx := context.WithValue(context.Background(), rawCaptureKey{}, capture)
		return h.recordHTTP(ctx, "test-provider", "eth_chainId", json.RawMessage(`[]`), []byte(`{"jsonrpc":"2.0","id":1,"result":"0x1"}`), http.StatusOK)
	}
	first := &rawCapture{ID: "first", Chain: f.chain.Key, Max: 2}
	second := &rawCapture{ID: "second", Chain: f.chain.Key, Max: 2}
	for _, capture := range []*rawCapture{first, first, second} {
		if err := record(capture); err != nil {
			t.Fatal(err)
		}
	}
	if len(first.Pins) != 1 || len(second.Pins) != 1 || first.Pins[0].Raw.ID == second.Pins[0].Raw.ID {
		t.Fatal("receipt was not independently pinned to its capture")
	}
	first.Sealed = true
	if err := record(first); err == nil {
		t.Fatal("deduplicated response was accepted by a sealed capture")
	}
}

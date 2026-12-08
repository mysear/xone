package service

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"slices"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
)

const EVMCommittedBodySourceScope = "EVM_COMMITTED_BODY_SOURCE"

// Keep the binary-safe literal result separate from the source metadata.
// A field verifier has to bind both to independently retained evidence.
type EVMCommittedBodySourceReceipt struct {
	Version    int                     `json:"version"`
	Scope      string                  `json:"scope"`
	Reference  domain.SnapshotRef      `json:"reference"`
	UnitSHA256 string                  `json:"unit_sha256"`
	UnitKind   string                  `json:"unit_kind"`
	Source     evm.NativeRPCBodySource `json:"source"`
	RPCBody    []byte                  `json:"rpc_body_base64"`
}

type nativeBodyObservationKey struct {
	provider string
	number   string
	digest   string
}

type nativeBodyCapture struct {
	Block  domain.BlockRef
	Source evm.NativeRPCBodySource
	Raw    ingest.RawRef
}

func (r rawRPCResponse) nativeBodyResult() (string, json.RawMessage) {
	if r.Kind != "raw-json-rpc-response" || r.Method != "eth_getBlockByNumber" || r.HTTPStatus != 0 {
		return "", nil
	}
	var params []json.RawMessage
	var number string
	if json.Unmarshal(r.Params, &params) != nil || len(params) != 2 || string(params[1]) != "true" ||
		json.Unmarshal(params[0], &number) != nil || !strings.HasPrefix(number, "0x") {
		return "", nil
	}
	var reply struct {
		Result json.RawMessage `json:"result"`
		Error  json.RawMessage `json:"error"`
	}
	if json.Unmarshal(r.Response, &reply) != nil || len(reply.Result) == 0 || reply.Result[0] != '{' ||
		(len(reply.Error) != 0 && string(reply.Error) != "null") {
		return "", nil
	}
	return number, reply.Result
}

func (g *rawCapture) tracksNativeBody() bool {
	return g.Kind == "baseline" || g.Kind == "fact" || g.Kind == "owner-settlement"
}

func (g *rawCapture) captureNativeBody(ctx context.Context) context.Context {
	return evm.WithNativeRPCBodySource(ctx, func(block domain.BlockRef, source evm.NativeRPCBodySource) {
		g.mu.Lock()
		defer g.mu.Unlock()
		lookup := nativeBodyObservationKey{provider: source.ProviderID, number: fmt.Sprintf("0x%x", block.Number), digest: source.RPCBodySHA256}
		raw, found := g.NativeBodyResponses[lookup]
		if !g.Sealed && found && block.ChainKey == g.Chain {
			g.NativeBody = &nativeBodyCapture{Block: block, Source: source, Raw: raw}
		}
	})
}

func validNativeBodyUnitKind(kind string) bool {
	return kind == "ONLINE_BASELINE_COMMIT" || kind == "BLOCK_COMMIT"
}

func (capture *nativeBodyCapture) matches(block domain.BlockRef) bool {
	return capture != nil && capture.Block == block && capture.Raw.ID != "" &&
		capture.Raw.Owner.Chain == block.ChainKey && capture.Raw.Owner.ProviderID == capture.Source.ProviderID &&
		capture.Raw.Owner.Height == 0 && capture.Source.Validate() == nil
}

func bindNativeBodyProof(proof *rawOwnerProof, capture *nativeBodyCapture, pins []RawPin) {
	if capture.matches(proof.Reference.Block) && slices.ContainsFunc(pins, func(pin RawPin) bool {
		return pin.Raw == capture.Raw
	}) {
		proof.NativeBody = capture
	}
}

func (m *RawMaintenance) committedNativeBodyProof(ctx context.Context, id string, ref domain.SnapshotRef, kind string) (rawOwnerProof, error) {
	chain := ref.Block.ChainKey
	state := m.chains[chain]
	if state == nil {
		return rawOwnerProof{}, ingest.ErrOwnership
	}
	ownerKey := func() string {
		m.mu.Lock()
		defer m.mu.Unlock()
		return state.nativeBodyOwnerRecords[id]
	}
	key := ownerKey()
	var records []reducer.OwnerRecord
	if key == "" {
		var err error
		records, err = m.s.stores[chain].OnlineOwnerRecordsForCommit(ctx, id, ref)
		if err != nil {
			return rawOwnerProof{}, err
		}
		// The ledger index is published before retiring the active record.
		// Recheck it after the scan in case retirement crossed this read.
		key = ownerKey()
	}
	if key != "" {
		record, err := m.lookupOwnerRecord(chain, key)
		if err != nil {
			return rawOwnerProof{}, err
		}
		records = []reducer.OwnerRecord{record}
	}
	var matched rawOwnerProof
	for _, record := range records {
		proof, err := decodeOwnerProof(record, chain)
		if err != nil || record.Kind != kind || record.Reference != ref || record.CommitID != id {
			return rawOwnerProof{}, ingest.ErrOwnership
		}
		if proof.NativeBody == nil {
			continue
		}
		if matched.NativeBody != nil {
			return rawOwnerProof{}, ingest.ErrOwnership
		}
		matched = proof
	}
	if matched.NativeBody == nil {
		return rawOwnerProof{}, ingest.ErrOwnership
	}
	pins, err := m.expandProofPins(ctx, chain, matched)
	if err != nil {
		return rawOwnerProof{}, err
	}
	if !slices.ContainsFunc(pins, func(pin RawPin) bool { return pin.Raw == matched.NativeBody.Raw }) {
		return rawOwnerProof{}, ingest.ErrOwnership
	}
	return matched, nil
}

func (s *Service) committedBodySource(w http.ResponseWriter, r *http.Request) {
	writeError := func(code int, reason string) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(code)
		_ = json.NewEncoder(w).Encode(map[string]string{"error": reason})
	}
	key := r.PathValue("chain")
	store := s.stores[key]
	maintenance := s.rawMaintenance
	if store == nil || maintenance == nil || s.cfg.Config.API.TLS == nil || r.TLS == nil || len(r.TLS.VerifiedChains) == 0 {
		http.NotFound(w, r)
		return
	}
	if r.Method != http.MethodGet {
		w.Header().Set("Allow", http.MethodGet)
		w.WriteHeader(http.StatusMethodNotAllowed)
		return
	}
	if auth := r.Header.Values("Authorization"); len(auth) != 1 || !s.matchesAPIBearer(auth[0]) {
		writeError(401, "UNAUTHORIZED")
		return
	}
	query := r.URL.Query()
	values := query["sequence"]
	id := r.PathValue("commit_id")
	decoded, err := hex.DecodeString(id)
	if len(query) != 1 || len(values) != 1 || len(decoded) != 32 || err != nil || hex.EncodeToString(decoded) != id {
		writeError(400, "EVM_BODY_SOURCE_ARGUMENTS")
		return
	}
	sequence, err := strconv.ParseUint(values[0], 10, 64)
	if err != nil || sequence == 0 || strconv.FormatUint(sequence, 10) != values[0] {
		writeError(400, "EVM_BODY_SOURCE_ARGUMENTS")
		return
	}
	ctx, cancel := context.WithTimeout(r.Context(), maintenance.operationTimeout())
	defer cancel()
	unavailable := func() {
		writeError(503, "EVM_BODY_SOURCE_UNAVAILABLE")
	}
	ctx, done, err := maintenance.enter(ctx)
	if err != nil {
		unavailable()
		return
	}
	defer done()
	moved := func() {
		writeError(409, reducer.ErrOwnerUnitMoved.Error())
	}
	unit, err := store.CurrentOwnerUnit(sequence)
	if errors.Is(err, reducer.ErrOwnerUnitMoved) {
		moved()
		return
	}
	if err != nil || !s.canServeReference(ctx, unit.Snapshot.Reference) {
		unavailable()
		return
	}
	actual, err := unit.CanonicalHash()
	if err != nil || actual != id || !validNativeBodyUnitKind(unit.Kind) {
		moved()
		return
	}
	proof, err := maintenance.committedNativeBodyProof(ctx, id, unit.Snapshot.Reference, unit.Kind)
	if err != nil {
		unavailable()
		return
	}
	raw, err := maintenance.readEvidence(ctx, key, proof.NativeBody.Raw)
	var response rawRPCResponse
	if err != nil || json.Unmarshal(raw, &response) != nil {
		unavailable()
		return
	}
	number, body := response.nativeBodyResult()
	if body == nil || number != fmt.Sprintf("0x%x", unit.Snapshot.Reference.Block.Number) ||
		rawDigest(body) != proof.NativeBody.Source.RPCBodySHA256 {
		unavailable()
		return
	}
	result := EVMCommittedBodySourceReceipt{
		Version: 1, Scope: EVMCommittedBodySourceScope, Reference: unit.Snapshot.Reference,
		UnitSHA256: id, UnitKind: unit.Kind, Source: proof.NativeBody.Source, RPCBody: body,
	}
	data, err := json.Marshal(result)
	if err != nil || len(data) > 64<<20 || !s.canServeReference(ctx, unit.Snapshot.Reference) {
		unavailable()
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	_, _ = w.Write(data)
}

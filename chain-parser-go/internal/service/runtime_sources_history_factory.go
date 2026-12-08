package service

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"net/url"
	"strconv"
	"strings"
	"time"

	"github.com/cockroachdb/pebble"
	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/reducer"
	"xone/chain-parser-go/internal/rpc"
)

const (
	historicalFactoryProvider = "verified-history-factory-v1"
	historicalFactoryVersion  = "aerodrome-slipstream"
)

var historicalFactoryKey = []byte("historical-factory-inbox/v1")

type historicalFactoryWork struct {
	Block       domain.BlockRef
	CommitID    string
	Proof       json.RawMessage
	Acquisition uint64
	Sealed      bool
	SealEpoch   uint64
}

type historicalFactorySeal struct {
	Epoch   uint64
	Sources [2]string
	Codes   map[string]string
}

func historicalFactoryRaw(raw ingest.RawRef) bool {
	return raw.Owner.ProviderID == historicalFactoryProvider || strings.HasPrefix(raw.Owner.ProviderID, historicalFactoryProvider+"/")
}

func historicalFactoryClient(history config.History, chain config.Chain, timeout time.Duration, maxBytes int) (*rpc.Client, error) {
	if !history.Enabled || history.MaxShare <= 0 || chain.Key != "evm:8453" || chain.Confirmation != "finalized" ||
		chain.BlockIntegrity != evm.ChainNativeCommitmentsV2 || chain.DynamicCatalog == nil {
		return nil, nil
	}
	configured := false
	for _, deployment := range chain.DynamicCatalog.Sources {
		if deployment.Version == historicalFactoryVersion {
			configured = true
			break
		}
	}
	if !configured {
		return nil, nil
	}
	var sources []string
	hosts := make(map[string]bool)
	for _, endpoint := range history.EVMRPCURLs[chain.Key] {
		u, err := url.Parse(endpoint)
		if err != nil || u.Hostname() == "" {
			return nil, ingest.ErrFactorySource
		}
		host := strings.ToLower(strings.TrimSuffix(u.Hostname(), "."))
		if ip := net.ParseIP(host); (ip != nil && ip.IsLoopback()) || host == "localhost" {
			host = "loopback:" + u.Port()
		}
		if !hosts[host] {
			sources = append(sources, endpoint)
			hosts[host] = true
		}
	}
	if len(sources) < 2 {
		return nil, nil
	}
	chain.RPCURLs = sources[:2]
	return newChainRPC(chain, timeout, maxBytes)
}

// The committed history receipt authenticates the bytes independently of the
// catalog. Complete this durable handoff before releasing its raw archive pin.
func (r *CatalogRuntime) retainHistoricalFactory(ctx context.Context, archive *ingest.Archive, receipt reducer.HistoryRawReceipt) error {
	if r.options.HistoryClient == nil {
		return nil
	}
	r.mu.Lock()
	pending, err := r.historicalFactoryInboxLocked()
	already := r.hasHistoricalFactoryLocked(receipt.Block) || r.revokedLocked(receipt.Block.Hash)
	r.mu.Unlock()
	if err != nil || already {
		return err
	}
	for _, item := range pending {
		if item.CommitID == receipt.CommitID || item.Block == receipt.Block {
			return nil
		}
	}
	var input ingest.RawRef
	for _, pin := range receipt.Pins {
		if pin.Raw.Owner.ProviderID != evm.NativeHistoryArchiveKind || pin.Raw.Owner.Height != receipt.Block.Number {
			continue
		}
		if input.ID != "" {
			return ingest.ErrCorrupt
		}
		input = pin.Raw
	}
	if input.ID == "" {
		return ingest.ErrCorrupt
	}
	chain := r.options.Chain
	evidence, err := readNativeHistoryEvidence(ctx, archive, input, chain)
	if err != nil {
		return err
	}
	if err := validateHistoryReplayOwner(receipt, evidence); err != nil {
		return err
	}
	var found bool
	for _, hint := range evidence.Candidates {
		if hint.Version == historicalFactoryVersion {
			found = true
			break
		}
	}
	if !found {
		return ingest.ErrCorrupt
	}
	proof := factoryHTTPProof{Header: evidence.Block, NativeEvidence: &evidence.Evidence, NativeSemanticsID: evidence.NativeSemanticsID}
	raw, err := json.Marshal(proof)
	if err != nil {
		return err
	}
	return r.enqueueHistoricalFactory(ctx, historicalFactoryWork{Block: receipt.Block, CommitID: receipt.CommitID, Proof: raw})
}

// The history scheduler gives independent old-source reads their own turn,
// separate from pin cleanup and the current owner's admission worker.
func (r *CatalogRuntime) checkPendingHistoricalFactory(ctx context.Context) (bool, error) {
	r.mu.Lock()
	pending, err := r.historicalFactoryInboxLocked()
	epoch := r.disk.Fence.CanonicalEpoch
	sealTurn := r.historicalSealTurn
	r.historicalSealTurn = !sealTurn
	var unsealed *historicalFactoryWork
	var recheck *historicalFactoryRecheck
	var revoked string
	if err == nil {
		for i := range pending {
			if r.revokedLocked(pending[i].Block.Hash) {
				revoked = pending[i].CommitID
				break
			}
			if unsealed == nil && !pending[i].Sealed {
				unsealed = &pending[i]
			}
		}
		if revoked == "" && (!sealTurn || unsealed == nil) {
			recheck = r.nextHistoricalFactoryRecheckLocked(pending, epoch)
		}
	}
	r.mu.Unlock()
	if err != nil {
		return false, err
	}
	if revoked != "" {
		return true, r.updateHistoricalFactoryInbox(revoked, nil, false)
	}
	if recheck != nil {
		return true, r.recheckHistoricalFactoryEpoch(ctx, *recheck, epoch)
	}
	if unsealed == nil {
		return false, nil
	}
	return true, r.sealHistoricalFactoryWork(ctx, *unsealed, epoch)
}

func (r *CatalogRuntime) sealHistoricalFactoryWork(ctx context.Context, work historicalFactoryWork, epoch uint64) error {
	var proof factoryHTTPProof
	err := json.Unmarshal(work.Proof, &proof)
	if err == nil {
		err = r.sealHistoricalFactory(ctx, &proof, epoch)
	}
	if err == nil {
		work.Proof, err = json.Marshal(proof)
		work.Sealed = err == nil
		work.SealEpoch = proof.Historical.Epoch
	}
	if err == nil {
		err = r.updateHistoricalFactoryInbox(work.CommitID, &work, false)
		if err == nil {
			return nil
		}
	}
	// The sealed envelope may exceed the inbox budget even when the unsealed
	// item fits. Rotate the original item if the sealed update fails.
	return errors.Join(err, r.updateHistoricalFactoryInbox(work.CommitID, nil, true))
}

type historicalFactoryRecheck struct {
	Hash  string
	Proof json.RawMessage
	Raw   ingest.RawRef
}

func (r *CatalogRuntime) nextHistoricalFactoryRecheckLocked(pending []historicalFactoryWork, epoch uint64) *historicalFactoryRecheck {
	if epoch == 0 {
		return nil
	}
	var work []historicalFactoryRecheck
	for _, item := range pending {
		if item.Sealed && item.SealEpoch != epoch && r.historicalEpoch[item.Block.Hash] != epoch && !r.revokedLocked(item.Block.Hash) {
			work = append(work, historicalFactoryRecheck{Hash: item.Block.Hash, Proof: item.Proof})
		}
	}
	for _, saved := range r.disk.Blocks {
		hash := saved.Block.Anchor.Hash
		if saved.Namespace == ingest.CatalogOnline && historicalFactoryRaw(saved.Block.Raw) && r.historicalEpoch[hash] != epoch && !r.revokedLocked(hash) {
			work = append(work, historicalFactoryRecheck{Hash: hash, Raw: saved.Block.Raw})
		}
	}
	if len(work) == 0 {
		return nil
	}
	index := r.historicalRecheck % len(work)
	r.historicalRecheck = index + 1
	return &work[index]
}

// Update by receipt identity because the history scheduler and the online actor
// may be finishing different inbox entries concurrently.
func (r *CatalogRuntime) updateHistoricalFactoryInbox(id string, replacement *historicalFactoryWork, rotate bool) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.closed {
		return ingest.ErrClosed
	}
	pending, err := r.historicalFactoryInboxLocked()
	if err != nil {
		return err
	}
	for i, current := range pending {
		if current.CommitID != id {
			continue
		}
		if replacement != nil && !rotate {
			pending[i] = *replacement
		} else {
			pending = append(pending[:i], pending[i+1:]...)
			if rotate {
				if replacement != nil {
					current = *replacement
				}
				pending = append(pending, current)
			}
		}
		return r.saveHistoricalFactoryInboxLocked(pending)
	}
	return ingest.ErrFactoryStale
}

func (r *CatalogRuntime) historicalFactoryInboxLocked() ([]historicalFactoryWork, error) {
	raw, closer, err := r.db.Get(historicalFactoryKey)
	if errors.Is(err, pebble.ErrNotFound) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer closer.Close()
	if int64(len(raw)) > r.options.Config.MaxBytes {
		return nil, ingest.ErrBudget
	}
	var envelope catalogEnvelope
	var pending []historicalFactoryWork
	if json.Unmarshal(raw, &envelope) != nil || envelope.Digest != rawDigest(envelope.Data) ||
		json.Unmarshal(envelope.Data, &pending) != nil || len(pending) > r.options.Config.MaxCandidates {
		return nil, ingest.ErrCorrupt
	}
	return pending, nil
}

func (r *CatalogRuntime) saveHistoricalFactoryInboxLocked(pending []historicalFactoryWork) error {
	encoded, err := runtimeDiscoveryEnvelope(pending, r.options.Config.MaxBytes)
	if err != nil {
		return err
	}
	return r.db.Set(historicalFactoryKey, encoded, pebble.Sync)
}

func (r *CatalogRuntime) enqueueHistoricalFactory(ctx context.Context, work historicalFactoryWork) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	if err := ctx.Err(); err != nil {
		return err
	}
	if r.closed {
		return ingest.ErrClosed
	}
	if r.hasHistoricalFactoryLocked(work.Block) || r.revokedLocked(work.Block.Hash) {
		return nil
	}
	pending, err := r.historicalFactoryInboxLocked()
	if err != nil {
		return err
	}
	for _, queued := range pending {
		if queued.Block == work.Block {
			return nil
		}
	}
	if len(pending) >= r.options.Config.MaxCandidates {
		return ingest.ErrBudget
	}
	return r.saveHistoricalFactoryInboxLocked(append(pending, work))
}

func (r *CatalogRuntime) hasHistoricalFactoryLocked(block domain.BlockRef) bool {
	for _, saved := range r.disk.Blocks {
		if saved.Namespace == ingest.CatalogOnline && saved.Block.Anchor.Height == block.Number && saved.Block.Anchor.Hash == block.Hash {
			return true
		}
	}
	return false
}

func (r *CatalogRuntime) verifyHistoricalFactoryCode(ctx context.Context, address string, ref ingest.RawRef) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	raw, err := r.options.Archive.Read(ref)
	if err != nil {
		return err
	}
	var proof factoryHTTPProof
	if json.Unmarshal(raw, &proof) != nil || proof.Historical == nil {
		return ingest.ErrFactorySource
	}
	deployment, err := r.deployment(address)
	if err != nil {
		return err
	}
	return catalogCheckCode(proof.Historical.Codes[address], deployment.FactoryCodeSHA256)
}

func (r *CatalogRuntime) sealHistoricalFactory(ctx context.Context, proof *factoryHTTPProof, epoch uint64) error {
	if r.options.HistoryClient == nil || proof.NativeEvidence == nil || proof.Historical != nil || epoch == 0 {
		return ingest.ErrFactorySource
	}
	configured, witnesses := r.options.HistoryClient.ProviderClients()
	if configured != 2 || len(witnesses) != 2 {
		return ingest.ErrFactorySource
	}
	chain := r.options.Chain
	chain.Pools = nil
	for _, endpoint := range witnesses {
		if err := endpoint.VerifyEVM(ctx, chain.Key, chain.Genesis); err != nil {
			return err
		}
	}
	limits, err := evm.NativeRuntimeLimits(chain)
	if err != nil {
		return err
	}
	coverage, err := evm.VerifyNativeReceiptEvidence(ctx, chain.Key, proof.Header, *proof.NativeEvidence, limits)
	if err != nil {
		return err
	}
	if err := coverage.RequireWholeBlockEvents(); err != nil {
		return err
	}
	proof.Receipts = coverage.CanonicalReceipts
	adapter := &evm.Adapter{Chain: chain, Client: r.options.HistoryClient}
	if err := adapter.VerifyNativeReceiptWitnesses(ctx, coverage, chain.ReceiptsMode, limits); err != nil {
		return err
	}
	seal := &historicalFactorySeal{Epoch: epoch, Codes: make(map[string]string)}
	for i, endpoint := range witnesses {
		seal.Sources[i] = endpoint.Providers()[0].ID
	}
	anchor := map[string]any{"blockHash": proof.Header.Hash, "requireCanonical": true}
	height, err := strconv.ParseUint(proof.Header.Number, 0, 64)
	if err != nil {
		return err
	}
	for _, entry := range r.options.Config.Sources {
		if entry.Version != historicalFactoryVersion || height < entry.Since || (entry.Until != 0 && height > entry.Until) {
			continue
		}
		var created bool
		for _, receipt := range coverage.CanonicalReceipts {
			for _, log := range receipt.Logs {
				if strings.EqualFold(log.Address, entry.Address) && len(log.Topics) > 0 && log.Topics[0] == ingest.FactoryCreationTopic(entry.Version) {
					created = true
					break
				}
			}
		}
		if !created {
			continue
		}
		for _, endpoint := range witnesses {
			var code string
			address := strings.ToLower(entry.Address)
			if err := endpoint.Call(ctx, "eth_getCode", []any{address, anchor}, &code); err != nil {
				return err
			}
			if err := catalogCheckCode(code, entry.FactoryCodeSHA256); err != nil {
				return err
			}
			seal.Codes[address] = code
		}
	}
	if len(seal.Codes) == 0 {
		return ingest.ErrFactoryEvent
	}
	proof.Historical = seal
	return ctx.Err()
}

func (r *CatalogRuntime) verifyHistoricalFactoryBlock(ctx context.Context, proof factoryHTTPProof) error {
	seal := proof.Historical
	if seal == nil || seal.Epoch == 0 || seal.Sources[0] == "" || seal.Sources[1] == "" || seal.Sources[0] == seal.Sources[1] || len(seal.Codes) == 0 {
		return ingest.ErrFactorySource
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	epoch := r.disk.Fence.CanonicalEpoch
	confirmed := r.historicalEpoch[proof.Header.Hash]
	if err := ctx.Err(); err != nil {
		return err
	}
	if r.closed || r.revokedLocked(proof.Header.Hash) {
		return ingest.ErrFactoryStale
	}
	if seal.Epoch == epoch || confirmed == epoch && epoch != 0 {
		r.rememberHistoricalEpochLocked(proof.Header.Hash, epoch)
		return nil
	}
	return ingest.ErrFactoryStale
}

func (r *CatalogRuntime) recheckHistoricalFactoryEpoch(ctx context.Context, work historicalFactoryRecheck, epoch uint64) error {
	raw := work.Proof
	if work.Raw.ID != "" {
		data, err := r.options.Archive.Read(work.Raw)
		if err != nil {
			return err
		}
		raw = data
	}
	var proof factoryHTTPProof
	if json.Unmarshal(raw, &proof) != nil || proof.Header.Hash != work.Hash || proof.Historical == nil ||
		proof.Historical.Epoch == 0 || proof.Historical.Epoch > epoch {
		return ingest.ErrCorrupt
	}
	// Verify the durable original evidence even when the existing seal already
	// names this epoch. Only the history scheduler can renew an older seal.
	if _, err := r.projectHTTPProofContext(ctx, proof); err != nil {
		return err
	}
	if proof.Historical.Epoch != epoch {
		if err := r.recheckHistoricalFactoryHeader(ctx, proof.Header); err != nil {
			return err
		}
	}
	r.mu.Lock()
	defer r.mu.Unlock()
	if r.disk.Fence.CanonicalEpoch != epoch || r.closed || r.revokedLocked(work.Hash) {
		return ingest.ErrFactoryStale
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	r.rememberHistoricalEpochLocked(work.Hash, epoch)
	return nil
}

func (r *CatalogRuntime) rememberHistoricalEpochLocked(hash string, epoch uint64) {
	if r.historicalEpoch[hash] == epoch {
		return
	}
	if r.historicalEpoch == nil || len(r.historicalEpoch) >= 2*r.options.Config.MaxCandidates {
		r.historicalEpoch = make(map[string]uint64)
	}
	r.historicalEpoch[hash] = epoch
}

func (r *CatalogRuntime) recheckHistoricalFactoryHeader(ctx context.Context, target evm.RawBlock) error {
	if r.options.HistoryClient == nil {
		return ingest.ErrFactorySource
	}
	ctx, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	configured, witnesses := r.options.HistoryClient.ProviderClients()
	if configured != 2 || len(witnesses) != 2 {
		return ingest.ErrFactorySource
	}
	for _, endpoint := range witnesses {
		if err := endpoint.VerifyEVM(ctx, r.options.Chain.Key, r.options.Chain.Genesis); err != nil {
			return err
		}
		var raw json.RawMessage
		if err := endpoint.Call(ctx, "eth_getBlockByNumber", []any{target.Number, false}, &raw); err != nil {
			return err
		}
		header, err := evm.VerifyChainHeaderJSON(ctx, r.options.Chain.Key, raw)
		if err != nil {
			return err
		}
		if err := verifyFactoryCanonicalHeader(target, header.Block); err != nil {
			return err
		}
	}
	return ctx.Err()
}

// Called by the normal chain actor after draining its own discovery cursor.
// One item per tick keeps history work off the canonical journal commit path.
func (s *Service) drainHistoricalFactory(ctx context.Context, ch config.Chain, owner domain.SnapshotRef) error {
	r := s.catalogRuntime[ch.Key]
	if r.options.HistoryClient == nil {
		return nil
	}
	r.mu.Lock()
	pending, err := r.historicalFactoryInboxLocked()
	var retry *catalogSavedBlock
	var work *historicalFactoryWork
	if err == nil {
		for i := range pending {
			item := &pending[i]
			if item.Sealed && !r.revokedLocked(item.Block.Hash) && (item.SealEpoch == owner.CanonicalEpoch || r.historicalEpoch[item.Block.Hash] == owner.CanonicalEpoch) {
				work = &pending[i]
				break
			}
		}
		if work == nil {
			retry = r.nextHistoricalFactoryRetryLocked()
		}
	}
	r.mu.Unlock()
	if err != nil || work == nil && retry == nil {
		return err
	}
	checkOwner := func() error {
		current, ready := s.stores[ch.Key].CurrentReference()
		if !ready || current != owner {
			return ingest.ErrFactoryStale
		}
		return s.providerRuntime[ch.Key].normal.check(ctx, runtimeFence(owner))
	}
	if err := checkOwner(); err != nil {
		return err
	}
	if retry != nil {
		return r.admitStagedFactoryBlock(ctx, runtimeAnchor(owner), runtimeFence(owner), retry.Block, checkOwner)
	}
	admissionErr := s.admitHistoricalFactory(ctx, ch, owner, *work, checkOwner)
	if admissionErr == nil {
		return r.updateHistoricalFactoryInbox(work.CommitID, nil, false)
	}
	if errors.Is(admissionErr, ingest.ErrRawReclaimed) {
		if work.Acquisition == ^uint64(0) {
			return errors.Join(admissionErr, ingest.ErrBudget)
		}
		work.Acquisition++
	}
	return errors.Join(admissionErr, r.updateHistoricalFactoryInbox(work.CommitID, work, true))
}

func (s *Service) admitHistoricalFactory(ctx context.Context, ch config.Chain, owner domain.SnapshotRef, work historicalFactoryWork, checkOwner func() error) error {
	if work.Block.ChainKey != ch.Key || work.Block.Number >= owner.Block.Number {
		return ingest.ErrFactoryStale
	}
	r := s.catalogRuntime[ch.Key]
	var proof factoryHTTPProof
	if err := json.Unmarshal(work.Proof, &proof); err != nil {
		return err
	}
	if proof.Historical == nil {
		return ingest.ErrCorrupt
	}
	block, err := r.projectHTTPProofContext(ctx, proof)
	if err != nil {
		return err
	}
	if block.Chain != work.Block.ChainKey || block.Anchor.Height != work.Block.Number || block.Anchor.Hash != work.Block.Hash || proof.Header.ParentHash != work.Block.ParentHash {
		return ingest.ErrCorrupt
	}
	// Keep one acquisition identity across interrupted admission. If the
	// archive reclaimed it between ticks, the durable inbox advances it.
	ownerRaw := ingest.Owner{Chain: block.Chain, Height: block.Anchor.Height, Hash: block.Anchor.Hash, ProviderID: historicalFactoryProvider + "/" + work.CommitID + "/" + strconv.FormatUint(work.Acquisition, 10)}
	return s.withHistoricalFactoryRaw(ctx, r, ownerRaw, work.Proof, func(ref ingest.RawRef) error {
		block.Raw = ref
		return r.admitStagedFactoryBlock(ctx, runtimeAnchor(owner), runtimeFence(owner), block, checkOwner)
	})
}

func (s *Service) withHistoricalFactoryRaw(ctx context.Context, catalog *CatalogRuntime, owner ingest.Owner, proof []byte, use func(ingest.RawRef) error) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	chain := catalog.options.Chain.Key
	archive := catalog.options.Archive
	if owner.Chain != chain || archive == nil {
		return ingest.ErrOwnership
	}
	if s.rawMaintenance != nil {
		bound, err := s.rawMaintenance.evidenceWriteArchive(ctx, chain, owner, proof)
		if err != nil {
			return err
		}
		if bound != archive {
			return ingest.ErrOwnership
		}
	}
	return archive.WithRaw(owner, proof, use)
}

func historicalFactoryCurrentReadContext(ctx context.Context) (context.Context, context.CancelFunc) {
	budget := 5 * time.Second
	if deadline, ok := ctx.Deadline(); ok {
		budget = min(budget, time.Until(deadline)/4)
	}
	return context.WithTimeout(ctx, budget)
}

func (r *CatalogRuntime) nextHistoricalFactoryRetryLocked() *catalogSavedBlock {
	blocks := r.disk.Blocks
	for offset := range blocks {
		index := (r.historicalRetry + offset) % len(blocks)
		saved := blocks[index]
		if saved.Namespace != ingest.CatalogOnline || !historicalFactoryRaw(saved.Block.Raw) || r.revokedLocked(saved.Block.Anchor.Hash) ||
			r.historicalEpoch[saved.Block.Anchor.Hash] != r.disk.Fence.CanonicalEpoch {
			continue
		}
		if !r.historicalAdmissionsReadyLocked(saved.Block.Anchor.Hash) {
			r.historicalRetry = (index + 1) % len(blocks)
			return &saved
		}
	}
	return nil
}

func (r *CatalogRuntime) historicalAdmissionsReadyLocked(hash string) bool {
	found := false
	for _, candidate := range r.candidates[ingest.CatalogOnline] {
		if candidate.BlockHash != hash {
			continue
		}
		found = true
		admitted := false
		for _, entry := range r.disk.Online {
			if entry.Admission.Candidate.ID == candidate.ID {
				admitted = true
				break
			}
		}
		if !admitted {
			return false
		}
	}
	return found
}

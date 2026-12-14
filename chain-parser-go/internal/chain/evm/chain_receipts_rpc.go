package evm

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/rpc"
)

type nativeProofReader struct {
	fullBodyDigest      [32]byte
	numberedProof       bool
	preferNumberedProof bool
	ctx                 context.Context
	cancel              context.CancelFunc
	client              *rpc.Client
	promoted            *rpc.Client
	baseMaxBytes        int
	budget              receiptProofBudget
	chainKey            string
	genesis             string
	limits              ReceiptProofLimits
}

func newNativeProofReader(ctx context.Context, a *Adapter, limits ReceiptProofLimits) (*nativeProofReader, error) {
	return openNativeProofReader(ctx, a, limits, "")
}

// The batch remembers the last endpoint that proved an account. A subsequent
// read can prefer it while it is healthy and reuse its checked chain identity.
type proofEndpointIdentity struct {
	url, chainKey, genesis string
	numberedProof          bool
}

func openNativeProofReader(ctx context.Context, a *Adapter, limits ReceiptProofLimits, proofURL string) (*nativeProofReader, error) {
	r, providers, err := newNativeProofScope(ctx, a, limits, proofURL, proofURL == "")
	if err != nil {
		return nil, err
	}
	if err := r.bindProvider(providers[0], nil); err != nil {
		r.cancel()
		return nil, err
	}
	return r, nil
}

func newNativeProofScope(ctx context.Context, a *Adapter, limits ReceiptProofLimits, proofURL string, primary bool) (*nativeProofReader, []*rpc.Client, error) {
	if err := limits.validate(); err != nil {
		return nil, nil, err
	}
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return nil, nil, errors.New("NATIVE_COMMITMENT_PROFILE_REQUIRED")
	}
	genesis, err := knownBodyGenesis(a.Chain.Key)
	if err != nil {
		return nil, nil, err
	}
	if !strings.EqualFold(genesis, a.Chain.Genesis) {
		return nil, nil, errors.New("BLOCK_BODY_FINGERPRINT")
	}
	if a.Client == nil || a.Client.HTTP == nil || a.Client.HTTP.Timeout <= 0 || a.Client.MaxBytes <= 0 {
		return nil, nil, errors.New("RECEIPT_PROOF_LIMITS_INVALID")
	}
	if err = ctx.Err(); err != nil {
		return nil, nil, err
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	var providers []*rpc.Client
	var promoted *rpc.Client
	if proofURL != "" {
		providers = a.Client.ProofProvider(proofURL)
	} else if primary {
		providers, promoted = a.Client.PrimaryProviderClients(ctx)
	} else {
		_, providers = a.Client.ProviderClients()
	}
	if len(providers) == 0 {
		cancel()
		return nil, nil, errors.New("NO_HEALTHY_PROVIDER")
	}
	r := &nativeProofReader{ctx: ctx, cancel: cancel, baseMaxBytes: a.Client.MaxBytes, budget: receiptProofBudget{remaining: limits.MaxBytes}, chainKey: a.Chain.Key, genesis: genesis, limits: limits, preferNumberedProof: proofURL != "" && a.Chain.ProofRPCBlockNumber}
	r.promoted = promoted
	return r, providers, nil
}

// Retry proof work on an eligible alternate endpoint within the original scope.
// Identity, wire payload and verification work all spend the original budget.
// Positive inconsistent proof evidence stops fallback. A verified header for
// another branch may be skipped when the caller has already pinned the branch.
func readNativeProofByProvider[T any](ctx context.Context, a *Adapter, limits ReceiptProofLimits, read func(*nativeProofReader) (T, error)) (T, error) {
	result, _, err := readNativeProofWithBudget(ctx, a, limits, nil, read)
	return result, err
}

func readNativeProofWithBudget[T any](ctx context.Context, a *Adapter, limits ReceiptProofLimits, accountEndpoint *proofEndpointIdentity, read func(*nativeProofReader) (T, error)) (_ T, used int, err error) {
	var empty T
	proofURL := ""
	if accountEndpoint != nil {
		proofURL = a.Chain.ProofRPCURL
	}
	r, providers, err := newNativeProofScope(ctx, a, limits, proofURL, accountEndpoint == nil)
	if err != nil {
		return empty, 0, err
	}
	defer r.cancel()
	defer func() { used = limits.MaxBytes - r.budget.remaining }()
	if accountEndpoint != nil && accountEndpoint.url != "" {
		for index, provider := range providers {
			if provider.URLs[0] == accountEndpoint.url {
				copy(providers[1:index+1], providers[:index])
				providers[0] = provider
				break
			}
		}
	}
	scope := r.ctx
	deadline, _ := scope.Deadline()
	for index, provider := range providers {
		if err = scope.Err(); err != nil {
			return empty, 0, err
		}
		attempt, cancel := context.WithTimeout(scope, provider.PrimaryReadTimeout(scope, deadline, len(providers)-index))
		r.ctx = rpc.WithTransportFailureScope(attempt, scope)
		r.fullBodyDigest = [32]byte{}
		var result T
		var identity *proofEndpointIdentity
		if accountEndpoint != nil {
			candidate := *accountEndpoint
			identity = &candidate
		}
		err = r.bindProvider(provider, identity)
		if err == nil {
			result, err = read(r)
		}
		attemptErr := attempt.Err()
		cancel()
		if err == nil && attemptErr == nil {
			if accountEndpoint != nil {
				identity.numberedProof = r.numberedProof
				*accountEndpoint = *identity
			}
			return result, 0, nil
		}
		if scopeErr := scope.Err(); scopeErr != nil {
			return empty, 0, scopeErr
		}
		if err == nil {
			err = attemptErr
		}
		if err == bootstrap.ErrBaselineTooOld {
			if accountEndpoint == nil {
				rpc.RejectBaselineProvider(ctx, provider.Providers()[0].ID)
			}
			continue
		}
		if errors.Is(err, ErrPinnedBlockMismatch) {
			continue
		}
		if errors.Is(err, rpc.ErrResponseLimit) {
			// Wire size can differ across providers. Keep the original proof
			// budget when trying another endpoint.
			continue
		}
		switch rpc.Classify(err) {
		case rpc.Unavailable, rpc.Transient, rpc.RateLimited, rpc.AccessDenied, rpc.BudgetExceeded:
		case rpc.Unsupported, rpc.InvalidRequest:
			if provider != r.promoted && (accountEndpoint == nil || rpc.Classify(err) == rpc.InvalidRequest) {
				return empty, 0, err
			}
		case rpc.Deadline:
			if !errors.Is(attemptErr, context.DeadlineExceeded) {
				return empty, 0, err
			}
		default:
			return empty, 0, err
		}
	}
	return empty, 0, err
}

func (r *nativeProofReader) bindProvider(provider *rpc.Client, verified *proofEndpointIdentity) error {
	r.client = provider
	r.client.HTTP = withProofBudget(r.client.HTTP, &r.budget)
	selected := proofEndpointIdentity{url: r.client.URLs[0], chainKey: r.chainKey, genesis: r.genesis}
	r.numberedProof = false
	if verified != nil && verified.url == selected.url && verified.chainKey == selected.chainKey && verified.genesis == selected.genesis {
		r.numberedProof = verified.numberedProof
		return nil
	}
	if err := r.checkProviderIdentity(); err != nil {
		return err
	}
	if verified != nil {
		*verified = selected
	}
	return nil
}

func (r *nativeProofReader) checkProviderIdentity() error {
	identity, err := r.call("eth_chainId", []any{})
	if err != nil {
		return err
	}
	var id string
	if json.Unmarshal(identity, &id) != nil {
		return errors.New("BLOCK_BODY_FINGERPRINT")
	}
	number, e := canonicalIndex(id)
	if e != nil || "evm:"+strconv.FormatUint(number, 10) != r.chainKey {
		return errors.New("BLOCK_BODY_FINGERPRINT")
	}
	err = rpc.VerifyEVMGenesis(r.genesis, r.call)
	if errors.Is(err, rpc.ErrWrongGenesis) {
		return errors.New("BLOCK_BODY_FINGERPRINT")
	}
	return err
}
func (r *nativeProofReader) call(method string, params []any) (json.RawMessage, error) {
	if r.client == nil {
		return nil, errors.New("EVM_BODY_SOURCE_RAW_FETCH_REQUIRED")
	}
	switch method {
	case "eth_chainId", "eth_getBlockByNumber", "eth_getBlockByHash", "eth_getBlockReceipts", "eth_getTransactionReceipt", "eth_getRawTransactionByHash", "eth_getProof", "eth_getCode":
	default:
		return nil, errors.New("NATIVE_PROOF_RPC_METHOD_FORBIDDEN")
	}
	if err := r.ctx.Err(); err != nil {
		return nil, err
	}
	_, encodingErr := json.Marshal(map[string]any{"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
	if encodingErr != nil {
		return nil, encodingErr
	}
	// Fixed work belongs to the logical call; payload bytes are charged by
	// the transport before each actual attempt, including retries.
	if err := r.budget.charge(128); err != nil {
		return nil, err
	}
	r.client.MaxBytes = min(r.baseMaxBytes, r.budget.remaining)
	if r.client.MaxBytes <= 0 {
		return nil, errors.New("RECEIPT_PROOF_BUDGET")
	}
	var raw json.RawMessage
	if err := r.client.Call(r.ctx, method, params, &raw); err != nil {
		if r.budget.remaining <= 0 {
			return nil, errors.New("RECEIPT_PROOF_BUDGET")
		}
		return nil, err
	}
	// The proof verifier charges decoded JSON and checks duplicate keys.
	// The transport already charged the original result in the HTTP body.
	if method == "eth_getProof" {
		return raw, nil
	}
	if err := r.budget.charge(len(raw)); err != nil {
		return nil, err
	}
	if err := rejectDuplicateReceiptKeys(raw); err != nil {
		return nil, err
	}
	return raw, nil
}

func projectFullRPCBlock(full json.RawMessage) (json.RawMessage, []json.RawMessage, error) {
	var fields map[string]json.RawMessage
	var body struct{ Transactions []json.RawMessage }
	if json.Unmarshal(full, &fields) != nil || json.Unmarshal(full, &body) != nil || body.Transactions == nil {
		return nil, nil, errors.New("BLOCK_TRANSACTIONS_MISSING")
	}
	hashes := make([]string, len(body.Transactions))
	for i, tx := range body.Transactions {
		var value struct{ Hash string }
		if json.Unmarshal(tx, &value) != nil || !receiptHex(value.Hash, 32) {
			return nil, nil, errors.New("BLOCK_INTEGRITY_TRANSACTION_HASH")
		}
		hashes[i] = canonicalReceiptIdentity(value.Hash)
	}
	fields["transactions"], _ = json.Marshal(hashes)
	header, err := json.Marshal(fields)
	return header, body.Transactions, err
}
func (r *nativeProofReader) fullBlock(height uint64) (ChainHeaderCommitment, ExecutionReceiptBlock, error) {
	return r.fullBlockTag(fmt.Sprintf("0x%x", height))
}
func (r *nativeProofReader) fullBlockTag(tag string) (ChainHeaderCommitment, ExecutionReceiptBlock, error) {
	raw, err := r.call("eth_getBlockByNumber", []any{tag, true})
	if errors.Is(err, rpc.ErrResponseLimit) {
		return r.blockHashList(tag)
	}
	if err != nil {
		return ChainHeaderCommitment{}, ExecutionReceiptBlock{}, err
	}
	return r.decodeFullBlock(tag, raw)
}

func (r *nativeProofReader) blockHashList(tag string) (ChainHeaderCommitment, ExecutionReceiptBlock, error) {
	var empty ChainHeaderCommitment
	var body ExecutionReceiptBlock
	r.fullBodyDigest = [32]byte{}
	raw, err := r.call("eth_getBlockByNumber", []any{tag, false})
	if err != nil {
		return empty, body, err
	}
	if err := r.budget.charge(len(raw) + 128); err != nil {
		return empty, body, err
	}
	header, err := VerifyChainHeaderJSON(r.ctx, r.chainKey, raw)
	if err != nil {
		return empty, body, err
	}
	if strings.HasPrefix(tag, "0x") && header.Block.Number != tag {
		return empty, body, errors.New("NATIVE_PROOF_HEIGHT")
	}
	if len(header.Block.Transactions) > r.limits.MaxTransactions {
		return empty, body, errors.New("RECEIPT_PROOF_TRANSACTION_BUDGET")
	}
	if err := validateBlockTransactions(header.Block); err != nil {
		return empty, body, err
	}
	if err := checkBlockReference(r.ctx, r.chainKey, header.Block); err != nil {
		return empty, body, err
	}
	return header, ExecutionReceiptBlock{Header: raw}, nil
}

func (r *nativeProofReader) decodeFullBlock(tag string, raw json.RawMessage) (ChainHeaderCommitment, ExecutionReceiptBlock, error) {
	var empty ChainHeaderCommitment
	var block ExecutionReceiptBlock
	if err := r.budget.charge(len(raw) + 128); err != nil {
		return empty, block, err
	}
	header, txs, err := projectFullRPCBlock(raw)
	if err != nil {
		return empty, block, err
	}
	proof, err := VerifyChainHeaderJSON(r.ctx, r.chainKey, header)
	if err != nil {
		return empty, block, err
	}
	if strings.HasPrefix(tag, "0x") && proof.Block.Number != tag {
		return empty, block, errors.New("NATIVE_PROOF_HEIGHT")
	}
	if len(txs) > r.limits.MaxTransactions {
		return empty, block, errors.New("RECEIPT_PROOF_TRANSACTION_BUDGET")
	}
	if err := checkBlockReference(r.ctx, r.chainKey, proof.Block); err != nil {
		return empty, block, err
	}
	r.fullBodyDigest = sha256.Sum256(raw)
	return proof, ExecutionReceiptBlock{Header: header, TransactionsJSON: txs}, nil
}
func (r *nativeProofReader) prepareBody(header ChainHeaderCommitment, block *ExecutionReceiptBlock, retainEncoded bool) error {
	if block.RawTransactions != nil {
		return nil
	}
	if block.TransactionsJSON == nil {
		raws := make([]string, len(header.Block.Transactions))
		for i, hash := range header.Block.Transactions {
			raw, err := r.readRawTransaction(hash)
			if err != nil {
				return err
			}
			raws[i] = raw
		}
		block.RawTransactions = raws
		return nil
	}
	// Full JSON is an explicit authority choice for V2. Only enumerated layouts
	// are reconstructed; another native type must supply real raw bytes.
	raws := make([]string, len(block.TransactionsJSON))
	needsRaw := false
	for i, raw := range block.TransactionsJSON {
		if err := r.ctx.Err(); err != nil {
			return err
		}
		encoded, err := encodeChainTransactionJSON(r.chainKey, header.Block, uint64(i), raw)
		if err != nil {
			if err.Error() != "NATIVE_TRANSACTION_RAW_REQUIRED" {
				return err
			}
			// The original response alone cannot reproduce this proof.
			r.fullBodyDigest = [32]byte{}
			raw, e := r.readRawTransaction(header.Block.Transactions[i])
			if e != nil {
				return e
			}
			raws[i] = raw
			needsRaw = true
		} else {
			raws[i] = "0x" + hex.EncodeToString(encoded)
		}
		if err := r.budget.charge(len(raws[i]) + 128); err != nil {
			return err
		}
	}
	if needsRaw || retainEncoded {
		block.RawTransactions = raws
		block.TransactionsJSON = nil
	}
	return nil
}

func (r *nativeProofReader) readRawTransaction(hash string) (string, error) {
	reply, err := r.call("eth_getRawTransactionByHash", []any{hash})
	if err != nil {
		return "", err
	}
	var raw string
	if json.Unmarshal(reply, &raw) != nil || !receiptHex(raw, -1) || len(raw) <= 2 {
		return "", errors.New("NATIVE_TRANSACTION_RAW_UNAVAILABLE")
	}
	if err := r.budget.charge((len(raw)-2)/2 + 128); err != nil {
		return "", err
	}
	payload, err := hex.DecodeString(raw[2:])
	if err != nil {
		return "", err
	}
	if err := verifyRawTransactionHash(r.chainKey, hash, payload); err != nil {
		return "", err
	}
	return raw, nil
}
func (r *nativeProofReader) receipts(block RawBlock, mode string) ([]Receipt, error) {
	switch mode {
	case "", "per-tx", "bulk-auto":
	default:
		return nil, errors.New("RECEIPTS_MODE_UNSUPPORTED")
	}
	if len(block.Transactions) > r.limits.MaxTransactions {
		return nil, errors.New("RECEIPT_PROOF_TRANSACTION_BUDGET")
	}
	var receipts []Receipt
	if mode == "bulk-auto" {
		raw, err := r.call("eth_getBlockReceipts", []any{block.Hash})
		if err != nil && !canSplitBulkReceipts(err) {
			return nil, err
		}
		if err == nil {
			if json.Unmarshal(raw, &receipts) != nil {
				return nil, errors.New("RPC_RESULT_INVALID")
			}
			if receipts == nil || len(receipts) != len(block.Transactions) {
				return nil, errors.New("INCOMPLETE_RECEIPTS")
			}
			for i := range receipts {
				if err := r.prepareReceipt(&receipts[i]); err != nil {
					return nil, err
				}
			}
		}
		if err != nil {
			mode = "per-tx"
		}
	}
	if mode != "bulk-auto" {
		receipts = make([]Receipt, 0, len(block.Transactions))
		for index, hash := range block.Transactions {
			raw, err := r.call("eth_getTransactionReceipt", []any{hash})
			if err != nil {
				return nil, err
			}
			var receipt Receipt
			if json.Unmarshal(raw, &receipt) != nil {
				return nil, errors.New("RPC_RESULT_INVALID")
			}
			if err := r.prepareReceipt(&receipt); err != nil {
				return nil, err
			}
			if err := validateReceiptPosition(r.ctx, block, &receipt, uint64(index)); err != nil {
				return nil, err
			}
			receipts = append(receipts, receipt)
		}
	}
	return receipts, nil
}

func (r *nativeProofReader) prepareReceipt(receipt *Receipt) error {
	if err := r.ctx.Err(); err != nil {
		return err
	}
	if !chargeReceipt(&r.budget.remaining, *receipt) {
		return errors.New("RECEIPT_PROOF_BUDGET")
	}
	canonicalizeReadReceipt(receipt)
	return nil
}

// ReadNativeReceiptCoverage is the explicit V2 path for complete native
// commitments. It uses one deadline and a shared decreasing budget across
// fingerprint, full body, receipts and successor-window acquisition. Legacy
// ReadReceiptsWithMode retains its strict own-header contract unchanged.
func (a *Adapter) ReadNativeReceiptCoverage(ctx context.Context, target RawBlock, mode string, limits ReceiptProofLimits) (VerifiedReceiptCoverage, error) {
	return a.readNativeReceiptCoverageCached(ctx, target, mode, limits, nil)
}
func (a *Adapter) readNativeReceiptCoverageCached(ctx context.Context, target RawBlock, mode string, limits ReceiptProofLimits, cached *ChainBlockBodyProof) (VerifiedReceiptCoverage, error) {
	return readNativeProofByProvider(ctx, a, limits, func(r *nativeProofReader) (VerifiedReceiptCoverage, error) {
		// A cached body may have come from another provider. Qualify that
		// endpoint before asking it for receipts, or recheck an explicitly
		// pinned height even on the original endpoint.
		if cached != nil && (blockReferenceCheck(ctx) != nil || cached.bodyProvider != r.providerDigest()) {
			header, _, err := r.blockHashList(target.Number)
			if err != nil {
				return VerifiedReceiptCoverage{}, err
			}
			if !sameReceiptAnchor(target, header.Block) {
				return VerifiedReceiptCoverage{}, errors.New("NATIVE_PROOF_TARGET_IDENTITY")
			}
		}
		return r.readReceiptCoverage(target, mode, cached)
	})
}

func (r *nativeProofReader) readReceiptCoverage(target RawBlock, mode string, cached *ChainBlockBodyProof) (VerifiedReceiptCoverage, error) {
	var empty VerifiedReceiptCoverage
	height, err := canonicalIndex(target.Number)
	if err != nil {
		return empty, err
	}
	var header ChainHeaderCommitment
	var body ExecutionReceiptBlock
	if cached == nil {
		header, body, err = r.fullBlock(height)
	} else {
		header, err = VerifyChainHeaderJSON(r.ctx, r.chainKey, cached.Header)
		if err == nil {
			canonical := header.Block
			canonical.Transactions = append([]string{}, header.Block.Transactions...)
			if r.chainKey == "evm:137" && height < 80084800 {
				derived, e := derivedBorReceiptHash(header.Block)
				if e != nil {
					return empty, e
				}
				if len(canonical.Transactions) > 0 && strings.EqualFold(canonical.Transactions[len(canonical.Transactions)-1], derived) {
					canonical.Transactions = canonical.Transactions[:len(canonical.Transactions)-1]
				}
			}
			if !sameReceiptAnchor(canonical, cached.CanonicalBlock) {
				return empty, errors.New("NATIVE_CACHED_BODY_IDENTITY")
			}
			// VerifyBorReceiptCoverage validates the same cached signed body
			// alongside the receipt root before any coverage can be returned.
			if r.chainKey != "evm:137" {
				canonicalHeader := header
				canonicalHeader.Block = canonical
				err = verifyRawBodyCommitment(r.ctx, r.chainKey, canonicalHeader, cached.RawTransactions, &r.budget)
			}
			body = ExecutionReceiptBlock{Header: cached.Header, RawTransactions: cached.RawTransactions}
		}
	}
	if err != nil {
		return empty, err
	}
	if !sameReceiptAnchor(target, header.Block) {
		return empty, errors.New("NATIVE_PROOF_TARGET_IDENTITY")
	}
	var opFeeParent, ethereumFeeParent json.RawMessage
	if header.needsOPFeeParent(r.chainKey) || header.needsEthereumFeeParent() {
		parent, err := r.call("eth_getBlockByHash", []any{header.Block.ParentHash, false})
		if err != nil {
			return empty, err
		}
		if r.chainKey == "evm:1" {
			err = verifyEthereumFeeParent(r.ctx, header, parent)
			ethereumFeeParent = parent
		} else {
			err = verifyOPFeeParent(r.ctx, r.chainKey, header, parent)
			opFeeParent = parent
		}
		if err != nil {
			return empty, err
		}
	}
	if r.chainKey == "evm:137" {
		if body.TransactionsJSON == nil && body.RawTransactions == nil {
			if _, _, err = r.prepareCanonicalBody(header, &body); err != nil {
				return empty, err
			}
		}
		return r.readBorReceiptCoverage(header.Block, body, mode)
	}
	sae := r.chainKey == "evm:43114" && header.SettledHeight != nil
	// Reuse the signed encodings during window verification. The verifier
	// still checks each block's transaction root against its committed header.
	if err = r.prepareBody(header, &body, sae); err != nil {
		return empty, err
	}
	if sae {
		return r.saeCoverage(target, header, body, mode)
	}
	receipts, err := r.receipts(header.Block, mode)
	if err != nil {
		return empty, err
	}
	body.Receipts = receipts
	if err = verifyExecutionBody(r.ctx, r.chainKey, header, body, &r.budget); err != nil {
		return empty, err
	}
	if err = VerifyChainReceiptRoot(r.ctx, r.chainKey, header.Block, receipts); err != nil {
		return empty, err
	}
	accountEncoding := "ethereum-account-rlp/v1"
	if r.chainKey == "evm:43114" {
		accountEncoding = "coreth-account-held-xchain-rlp/v1"
	}
	coverage := VerifiedReceiptCoverage{ChainKey: r.chainKey, Block: header.Block, CanonicalBlock: header.Block, CanonicalReceipts: receipts, CanonicalBodyProven: true, CanonicalReceiptsProven: true, WholeBlockReceiptEventsProven: true, SystemObservationCoverage: "all-canonical-receipts-committed", NativeSemanticsID: r.chainKey + "/native-header-body-receipts/v2", ActivationID: header.HeaderEncoding, ReceiptAuthority: "header-receipts-root", ReceiptRoot: header.ReceiptsRoot, WindowStart: height, WindowEnd: height, StateAnchor: &ExecutionStateAnchor{Height: height, BlockHash: header.Block.Hash, StateRoot: header.StateRoot, SettlingHeight: height, SettlingHash: header.Block.Hash, Authority: "native-post-execution-header-state-root", AccountEncodingID: accountEncoding}}
	if err = attachNativeSemantics(&coverage, header); err != nil {
		return empty, err
	}
	coverage.OPRegolithFeeInputs, err = projectOPRegolithFeeInputs(r.ctx, coverage, header, body, &r.budget)
	if err == nil {
		coverage.OPPackedFeeInputs, err = projectOPPackedFeeInputs(r.ctx, coverage, header, body, &r.budget)
	}
	if err != nil {
		return empty, err
	}
	bodyCopy := body
	version := uint64(1)
	if len(opFeeParent) != 0 || len(ethereumFeeParent) != 0 {
		version = nativeReceiptEvidenceWithFeeParent
	}
	coverage.OPParentBaseFeeProven = len(opFeeParent) != 0
	coverage.EthereumParentBaseFeeProven = len(ethereumFeeParent) != 0
	coverage.Evidence = &NativeReceiptEvidence{SchemaVersion: version, ChainKey: r.chainKey, GenesisHash: r.genesis, NativeSemanticsID: coverage.NativeSemanticsID, Kind: "own-header-receipts", Block: &bodyCopy, OPFeeParent: opFeeParent, EthereumFeeParent: ethereumFeeParent}
	coverage.ProofBytesUsed += r.limits.MaxBytes - r.budget.remaining
	return coverage, nil
}

func (r *nativeProofReader) readBorReceiptCoverage(block RawBlock, body ExecutionReceiptBlock, mode string) (VerifiedReceiptCoverage, error) {
	receipts, err := r.receipts(block, mode)
	if err != nil {
		return VerifiedReceiptCoverage{}, err
	}
	limits := r.limits
	limits.MaxBytes = r.budget.remaining
	proof := BorReceiptProof{ChainKey: r.chainKey, GenesisHash: r.genesis, Header: body.Header, TransactionsJSON: body.TransactionsJSON, RawTransactions: body.RawTransactions}
	return r.accountVerifiedCoverage(VerifyBorReceiptCoverage(r.ctx, block, receipts, proof, limits))
}

var errPinnedSAELookaheadMismatch = errors.New("SAE_PINNED_LOOKAHEAD_MISMATCH")

func (r *nativeProofReader) saeCoverage(target RawBlock, targetHeader ChainHeaderCommitment, targetBody ExecutionReceiptBlock, mode string) (VerifiedReceiptCoverage, error) {
	var empty VerifiedReceiptCoverage
	height, _ := canonicalIndex(target.Number)
	headers := map[uint64]json.RawMessage{height: targetBody.Header}
	decoded := map[uint64]ChainHeaderCommitment{height: targetHeader}
	var settling uint64
	previous := targetHeader
	for ahead := uint64(1); ahead <= r.limits.MaxLookahead; ahead++ {
		if len(headers) >= r.limits.MaxHeaders || ahead > ^uint64(0)-height {
			return empty, errors.New("SAE_HEADER_BUDGET")
		}
		raw, err := r.call("eth_getBlockByNumber", []any{fmt.Sprintf("0x%x", height+ahead), false})
		if err != nil {
			return empty, err
		}
		if err = r.budget.charge(len(raw) + 256); err != nil {
			return empty, err
		}
		next, err := VerifyChainHeaderJSON(r.ctx, r.chainKey, raw)
		if err != nil {
			return empty, err
		}
		if err := checkBlockReference(r.ctx, r.chainKey, next.Block); err != nil {
			if errors.Is(err, ErrPinnedBlockMismatch) {
				return empty, errors.Join(errPinnedSAELookaheadMismatch, err)
			}
			return empty, err
		}
		if next.Block.Number != fmt.Sprintf("0x%x", height+ahead) || !validSAEHeaderLink(previous, next) {
			return empty, errors.New("SAE_HEADER_CHAIN_INVALID")
		}
		headers[height+ahead] = raw
		decoded[height+ahead] = next
		if *next.SettledHeight >= height {
			settling = height + ahead
			break
		}
		previous = next
	}
	if settling == 0 {
		return empty, errors.New("SAE_SETTLEMENT_NOT_YET_PROVEN")
	}
	start, end := *decoded[settling-1].SettledHeight+1, *decoded[settling].SettledHeight
	if end < start || end > settling || end-start+1 > uint64(r.limits.MaxWindowBlocks) || settling-start+1 > uint64(r.limits.MaxHeaders) {
		return empty, errors.New("SAE_WINDOW_BUDGET")
	}
	window := make([]ExecutionReceiptBlock, 0, end-start+1)
	transactions := 0
	for n := start; n <= end; n++ {
		header, block := targetHeader, targetBody
		if n != height {
			var err error
			header, block, err = r.fullBlock(n)
			if err != nil {
				return empty, err
			}
			if known, ok := decoded[n]; ok && known.Block.Hash != header.Block.Hash {
				return empty, errors.New("SAE_WINDOW_REORG")
			}
			if err = r.prepareBody(header, &block, true); err != nil {
				return empty, err
			}
			headers[n] = block.Header
			decoded[n] = header
		}
		if header.SettledHeight == nil {
			return empty, errors.New("SAE_ACTIVATION_REQUIRED")
		}
		if n > start && !validSAEHeaderLink(decoded[n-1], header) {
			return empty, errors.New("SAE_HEADER_CHAIN_INVALID")
		}
		if successor, known := decoded[n+1]; n < settling && known && !validSAEHeaderLink(header, successor) {
			return empty, errors.New("SAE_HEADER_CHAIN_INVALID")
		}
		transactions += len(header.Block.Transactions)
		if transactions > r.limits.MaxTransactions {
			return empty, errors.New("RECEIPT_PROOF_TRANSACTION_BUDGET")
		}
		receipts, err := r.receipts(header.Block, mode)
		if err != nil {
			return empty, err
		}
		if err = validateReceiptsContext(r.ctx, header.Block, receipts); err != nil {
			return empty, err
		}
		block.Receipts = receipts
		window = append(window, block)
		if n == end {
			break
		}
	}
	proof := SAEExecutionProof{ChainKey: r.chainKey, GenesisHash: r.genesis, Window: window}
	for n := start; n <= settling; n++ {
		raw, ok := headers[n]
		if !ok {
			return empty, errors.New("SAE_WINDOW_HEADER_MISSING")
		}
		proof.Headers = append(proof.Headers, raw)
		if n == settling {
			break
		}
	}
	limits := r.limits
	limits.MaxBytes = r.budget.remaining
	return r.accountVerifiedCoverage(VerifySAEExecutionProof(r.ctx, target, proof, limits))
}

// The stand-alone verifiers use a sub-budget for decoding the supplied evidence.
// Charge that work to this reader before it can make any further RPC calls.
func (r *nativeProofReader) accountVerifiedCoverage(coverage VerifiedReceiptCoverage, err error) (VerifiedReceiptCoverage, error) {
	if err == nil {
		err = r.budget.charge(coverage.ProofBytesUsed)
	}
	coverage.ProofBytesUsed = r.limits.MaxBytes - r.budget.remaining
	return coverage, err
}

// ReadNativeBlockProof verifies the native header and canonical body. Bor's
// derived RPC suffix is retained explicitly as an uncommitted observation;
// CanonicalBlock, not the full RPC list, identifies transactionsRoot members.
func (a *Adapter) ReadNativeBlockProof(ctx context.Context, tag string, limits ReceiptProofLimits) (ChainBlockBodyProof, error) {
	if _, err := canonicalIndex(tag); err == nil {
		return readNativeProofByProvider(ctx, a, limits, func(r *nativeProofReader) (ChainBlockBodyProof, error) {
			return r.readBlockProof(tag)
		})
	}
	var empty ChainBlockBodyProof
	r, err := newNativeProofReader(ctx, a, limits)
	if err != nil {
		return empty, err
	}
	defer r.cancel()
	return r.readBlockProof(tag)
}

func (r *nativeProofReader) readBlockProof(tag string) (ChainBlockBodyProof, error) {
	var empty ChainBlockBodyProof
	if err := validateNativeBlockTag(tag); err != nil {
		return empty, err
	}
	header, body, err := r.fullBlockTag(tag)
	if err != nil {
		return empty, err
	}
	return r.proveBody(header, body)
}

const nativeRawTransactionAuthority = "native-raw"

func (r *nativeProofReader) proveBody(header ChainHeaderCommitment, body ExecutionReceiptBlock) (ChainBlockBodyProof, error) {
	var empty ChainBlockBodyProof
	encodingAuthority := "standard-signed-json+enumerated-native-rlp/native-raw-if-required"
	if body.TransactionsJSON == nil && body.RawTransactions == nil {
		encodingAuthority = nativeRawTransactionAuthority
	}
	canonical, system, err := r.prepareCanonicalBody(header, &body)
	if err != nil {
		return empty, err
	}
	canonicalHeader := header
	canonicalHeader.Block = canonical
	// Check the exact signed encodings that will be returned as evidence.
	if err = verifyRawBodyCommitment(r.ctx, r.chainKey, canonicalHeader, body.RawTransactions, &r.budget); err != nil {
		return empty, err
	}
	sem, err := ResolveNativeSemantics(r.chainKey, header)
	if err != nil {
		return empty, err
	}
	if !sem.Admitted {
		return empty, errors.New("NATIVE_SOURCE_ACTIVATION_NOT_ADMITTED")
	}
	scope := fullBodyCoverage
	height, _ := canonicalIndex(header.Block.Number)
	if r.chainKey == "evm:137" && height < 80084800 {
		scope = borBodyCoverage
	}
	return ChainBlockBodyProof{
		verifiedRPCBodyDigest: r.fullBodyDigest, bodyProvider: r.providerDigest(),
		Block: header.Block, CanonicalBlock: canonical, Header: body.Header, HeaderCommitment: header,
		RawTransactions: body.RawTransactions, UncommittedSystemTransactionIDs: system,
		BodyCoverageScope: scope, NativeSemantics: &sem, ProofBytesUsed: r.limits.MaxBytes - r.budget.remaining,
		TransactionEncodingAuthority: encodingAuthority,
	}, nil
}

func (r *nativeProofReader) providerDigest() [32]byte {
	if r.client == nil {
		return [32]byte{} // Offline verifier has no endpoint.
	}
	return sha256.Sum256([]byte(r.client.URLs[0]))
}

// prepareCanonicalBody prepares signed encodings for the body verifier. Bor's
// legacy system observation remains outside the canonical transaction trie.
func (r *nativeProofReader) prepareCanonicalBody(header ChainHeaderCommitment, body *ExecutionReceiptBlock) (RawBlock, []string, error) {
	height, _ := canonicalIndex(header.Block.Number)
	canonical := header.Block
	canonical.Transactions = append([]string{}, header.Block.Transactions...)
	system := []string{}
	if r.chainKey == "evm:137" && height < 80084800 {
		derived, err := derivedBorReceiptHash(header.Block)
		if err != nil {
			return RawBlock{}, nil, err
		}
		for i, hash := range header.Block.Transactions {
			if strings.EqualFold(hash, derived) {
				if i != len(header.Block.Transactions)-1 {
					return RawBlock{}, nil, errors.New("BOR_SYSTEM_POSITION_INVALID")
				}
				system = append(system, hash)
				canonical.Transactions = canonical.Transactions[:i]
				if body.TransactionsJSON != nil {
					body.TransactionsJSON = body.TransactionsJSON[:i]
				}
			}
		}
	}
	canonicalHeader := header
	canonicalHeader.Block = canonical
	return canonical, system, r.prepareBody(canonicalHeader, body, true)
}

// ReadNativeAccountProof reads explicit physical EIP-1186 storage keys.
// Contract logical slots use ReadNativeContractAccountProof; this physical
// API does not infer imported-asset or skip-transform semantics from key bits.
func (a *Adapter) ReadNativeAccountProof(ctx context.Context, coverage VerifiedReceiptCoverage, address string, keys []string, limits ReceiptProofLimits) (VerifiedAccountCommitment, error) {
	var empty VerifiedAccountCommitment
	if coverage.ChainKey != a.Chain.Key || !coverage.CanonicalBodyProven || !coverage.CanonicalReceiptsProven || coverage.NativeSemanticsID == "" {
		return empty, errors.New("STATE_PROOF_COVERAGE_REQUIRED")
	}
	anchor, err := coverage.TargetStateAnchor()
	if err != nil {
		return empty, err
	}
	if !receiptHex(address, 20) || len(keys) > 4096 {
		return empty, errors.New("STATE_PROOF_REQUEST_INVALID")
	}
	slots := make([]string, 0, len(keys))
	selected := map[string]bool{}
	for _, key := range keys {
		bytes, err := storageProofKey(key)
		if err != nil {
			return empty, err
		}
		normalized := "0x" + hex.EncodeToString(bytes)
		if selected[normalized] {
			return empty, errors.New("STATE_STORAGE_PROOF_DUPLICATE")
		}
		selected[normalized] = true
		slots = append(slots, normalized)
	}
	var endpoint proofEndpointIdentity
	proof, _, err := readNativeProofWithBudget(ctx, a, limits, &endpoint, func(r *nativeProofReader) (VerifiedAccountCommitment, error) {
		account, err := r.proveExecutionAccount(*anchor, address, slots)
		if err != nil {
			return empty, err
		}
		if len(account.StorageValues) != len(selected) {
			return empty, errors.New("STATE_STORAGE_REQUEST_COVERAGE")
		}
		for key := range selected {
			if _, ok := account.StorageValues[key]; !ok {
				return empty, errors.New("STATE_STORAGE_REQUEST_COVERAGE")
			}
		}
		return account, nil
	})
	return proof, err
}

func validateNativeBlockTag(tag string) error {
	switch tag {
	case "latest", "safe", "finalized", "earliest":
		return nil
	default:
		_, err := canonicalIndex(tag)
		if err != nil {
			return errors.New("NATIVE_BLOCK_TAG_INVALID")
		}
		return nil
	}
}

// ReadNativeSettledBlockProof explicitly selects an already-settled execution
// for normal head ingestion. Exact historical requests should instead use
// ReadNativeBlockProof and acquire their successor proof without changing height.
func (a *Adapter) ReadNativeSettledBlockProof(ctx context.Context, tag string, limits ReceiptProofLimits) (ChainBlockBodyProof, error) {
	var empty ChainBlockBodyProof
	if err := validateNativeBlockTag(tag); err != nil {
		return empty, err
	}
	probe := newNativeHeadProbe(limits, tag, a.OnlineMaxAgeMS)
	var pinned *nativeHeadView
	return readNativeProofByProvider(ctx, a, limits, func(r *nativeProofReader) (ChainBlockBodyProof, error) {
		if pinned == nil {
			view, err := probe.selectView(r, tag)
			if err != nil {
				return empty, err
			}
			pinned = &view
		} else {
			probe.reader = r
			if err := probe.confirm(pinned.tip.Block.Number, pinned.tip.Block.Hash); err != nil {
				return empty, err
			}
		}
		height, _ := canonicalIndex(pinned.settled.Number)
		header, body, err := r.fullBlock(height)
		if err != nil {
			return empty, err
		}
		if header.Block.Hash != pinned.settled.Hash {
			return empty, errors.New("NATIVE_PROOF_HEAD_REORG")
		}
		proof, err := r.proveBody(header, body)
		if err != nil {
			return empty, err
		}
		observed := pinned.tip.Block
		proof.ObservedHead = &observed
		if len(pinned.successors) > 0 {
			settled, err := blockReference(a.Chain.Key, pinned.settled)
			if err != nil {
				return empty, err
			}
			proof.observedSettlement = append(pinned.successors, settled)
		}
		proof.ProofBytesUsed = r.limits.MaxBytes - r.budget.remaining
		return proof, nil
	})
}

// readNativeContractAccountProof uses physical keys on eth_getProof. The MPT
// verifier remains physical; contract interpretation is applied only afterwards.
func (a *Adapter) readNativeContractAccountProof(ctx context.Context, anchor ExecutionStateAnchor, address string, plan contractStoragePlan, limits ReceiptProofLimits, endpoint *proofEndpointIdentity) (out VerifiedContractAccountCommitment, used int, err error) {
	if err = limits.validate(); err != nil {
		return out, 0, err
	}
	encoding, err := contractStorageEncoding(ContractStorageSource{ChainKey: a.Chain.Key, GenesisHash: a.Chain.Genesis}, anchor)
	if err != nil {
		return out, 0, err
	}
	if encoding != plan.encoding {
		return out, 0, errors.New("STATE_CONTRACT_STORAGE_ENCODING_UNSUPPORTED")
	}
	if !receiptHex(address, 20) {
		return out, 0, errors.New("STATE_PROOF_REQUEST_INVALID")
	}
	if endpoint == nil {
		endpoint = &proofEndpointIdentity{}
	}
	out, used, err = readNativeProofWithBudget(ctx, a, limits, endpoint, func(r *nativeProofReader) (VerifiedContractAccountCommitment, error) {
		account, err := r.proveExecutionAccount(anchor, address, plan.physicalKeys)
		if err != nil {
			return VerifiedContractAccountCommitment{}, err
		}
		return projectContractAccount(r.ctx, plan, account, &r.budget)
	})
	if err != nil {
		return out, used, err
	}
	out.ProofBytesUsed = used
	return out, used, nil
}

func numberedProofFallback(err error) bool {
	return err != nil && !errors.Is(err, rpc.ErrRecordingFailed) &&
		(err.Error() == "RPC_ERROR_-32602" || errors.Is(err, rpc.ErrProofBlockStateUnavailable))
}

func (r *nativeProofReader) proveExecutionAccount(anchor ExecutionStateAnchor, address string, physicalKeys []string) (VerifiedAccountCommitment, error) {
	var empty VerifiedAccountCommitment
	args := []any{strings.ToLower(address), physicalKeys, map[string]any{"blockHash": anchor.BlockHash, "requireCanonical": true}}
	useNumber := r.preferNumberedProof || r.numberedProof
	var raw json.RawMessage
	var err error
	if !useNumber {
		raw, err = r.call("eth_getProof", args)
		useNumber = numberedProofFallback(err)
	}
	if useNumber {
		// The number is a transport selector only. Verification still uses the
		// committed target state root, including successor settlement on Coreth.
		args[2] = fmt.Sprintf("0x%x", anchor.Height)
		raw, err = r.call("eth_getProof", args)
	}
	if err != nil {
		return empty, err
	}
	account, err := verifyExecutionAccountProof(r.ctx, anchor, raw, r.budget.remaining, true)
	if err != nil {
		return empty, err
	}
	if err = r.budget.charge(account.proofBytesUsed); err != nil {
		return empty, err
	}
	if !strings.EqualFold(account.Address, address) {
		return empty, errors.New("STATE_STORAGE_REQUEST_COVERAGE")
	}
	r.numberedProof = useNumber
	return account, nil
}

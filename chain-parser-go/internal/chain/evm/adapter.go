package evm

import (
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"time"
	"xone/chain-parser-go/internal/bootstrap"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

type Adapter struct {
	OnlineMaxAgeMS    uint64 // moving online heads only; numeric history and signed checkpoint reads keep their exact target
	OPOriginProofFile string
	OPOriginMaxAgeMS  uint64
	Client            *rpc.Client
	Chain             config.Chain
	nativeCode        *nativeBlockCode
	// OnComplete runs only after receipts/root/witness, pool state, and the
	// final canonical anchor have all passed. An error backpressures the read.
	OnComplete        func(context.Context, RawBlock, []Receipt) error
	OnHistoryEvidence func(context.Context, NativeHistoryEvidence) error
}

// CopyWithChain preserves source callbacks when selecting a smaller scope.
func (a *Adapter) CopyWithChain(chain config.Chain) *Adapter {
	copy := *a
	copy.Chain = chain
	return &copy
}

type RawBlock struct {
	NativeBodyProof    *ChainBlockBodyProof     `json:"-"`
	NativeCoverage     *VerifiedReceiptCoverage `json:"-"`
	ObservedHead       *RawBlock                `json:"-"`
	CurrentStateAnchor *ExecutionStateAnchor    `json:"-"`
	nativeSession      *nativeReadSession
	nativeContext      context.Context
	Number             string   `json:"number"`
	Hash               string   `json:"hash"`
	ParentHash         string   `json:"parentHash"`
	Timestamp          string   `json:"timestamp"`
	Transactions       []string `json:"transactions"`
	ReceiptsRoot       string   `json:"receiptsRoot"`
	StateRoot          string   `json:"stateRoot,omitempty"`
	GasUsed            string   `json:"gasUsed,omitempty"`
	LogsBloom          string   `json:"logsBloom,omitempty"`
}
type Log struct {
	BlockHash   string   `json:"blockHash"`
	BlockNumber string   `json:"blockNumber,omitempty"`
	TxHash      string   `json:"transactionHash"`
	TxIndex     string   `json:"transactionIndex"`
	Index       string   `json:"logIndex"`
	Removed     bool     `json:"removed"`
	Address     string   `json:"address"`
	Topics      []string `json:"topics"`
	Data        string   `json:"data"`
}
type Receipt struct {
	invalidChainEncoding   bool
	GasUsed                string `json:"gasUsed,omitempty"`
	DepositNonce           string `json:"depositNonce,omitempty"`
	DepositReceiptVersion  string `json:"depositReceiptVersion,omitempty"`
	invalidTypeEncoding    bool
	invalidOutcomeEncoding bool
	BlockHash              string `json:"blockHash"`
	BlockNumber            string `json:"blockNumber,omitempty"`
	TxHash                 string `json:"transactionHash"`
	TxIndex                string `json:"transactionIndex"`
	Logs                   []Log  `json:"logs"`
	Type                   string `json:"type,omitempty"`
	Status                 string `json:"status,omitempty"`
	PostState              string `json:"root,omitempty"`
	CumulativeGasUsed      string `json:"cumulativeGasUsed"`
	LogsBloom              string `json:"logsBloom"`
}

func quantity(s string) (uint64, error) {
	if !strings.HasPrefix(s, "0x") {
		return 0, errors.New("INVALID_HEX_QUANTITY")
	}
	return strconv.ParseUint(s[2:], 16, 64)
}

// canonicalIndex rejects non-quantity spellings that otherwise alias the same
// position (for example 0x01 and 0x1).
func canonicalIndex(value string) (uint64, error) {
	index, err := quantity(value)
	if err != nil || value != fmt.Sprintf("0x%x", index) {
		return 0, errors.New("INVALID_HEX_QUANTITY")
	}
	return index, nil
}

func validateBlockTransactions(b RawBlock) error {
	if b.Transactions == nil {
		return errors.New("BLOCK_TRANSACTIONS_MISSING")
	}
	seen := make(map[string]bool, len(b.Transactions))
	for _, tx := range b.Transactions {
		if tx == "" || seen[tx] {
			return errors.New("BLOCK_TRANSACTION_IDENTITY")
		}
		seen[tx] = true
	}
	return nil
}

func receiptHex(value string, width int) bool {
	if !strings.HasPrefix(value, "0x") || len(value)%2 != 0 {
		return false
	}
	raw := value[2:]
	if width >= 0 && len(raw) != width*2 {
		return false
	}
	_, err := hex.DecodeString(raw)
	return err == nil
}
func validateReceiptLogEncoding(log Log) error {
	if !receiptHex(log.Address, 20) || !receiptHex(log.Data, -1) || log.Topics == nil || len(log.Topics) > 4 {
		return errors.New("LOG_ENCODING")
	}
	for _, topic := range log.Topics {
		if !receiptHex(topic, 32) {
			return errors.New("LOG_ENCODING")
		}
	}
	return nil
}

func ValidateReceipts(b RawBlock, receipts []Receipt) error {
	return validateReceiptsContext(context.Background(), b, receipts)
}

func validateReceiptsContext(ctx context.Context, b RawBlock, receipts []Receipt) error {
	if ctx.Err() != nil {
		return errors.New("RPC_DEADLINE")
	}
	if err := validateBlockTransactions(b); err != nil {
		return err
	}
	if len(receipts) != len(b.Transactions) {
		return errors.New("INCOMPLETE_RECEIPTS")
	}
	seen := map[uint64]bool{}
	ordered := make([]*Receipt, len(receipts))
	for i := range receipts {
		if ctx.Err() != nil {
			return errors.New("RPC_DEADLINE")
		}
		r := &receipts[i]
		idx, e := canonicalIndex(r.TxIndex)
		if e != nil || idx >= uint64(len(b.Transactions)) || ordered[idx] != nil {
			return errors.New("RECEIPT_IDENTITY")
		}
		if e := validateReceiptPosition(ctx, b, r, idx); e != nil {
			return e
		}
		ordered[idx] = r
		for _, l := range r.Logs {
			if ctx.Err() != nil {
				return errors.New("RPC_DEADLINE")
			}
			li, _ := canonicalIndex(l.Index) // checked by validateReceiptPosition
			if seen[li] {
				return errors.New("DUPLICATE_LOG")
			}
			seen[li] = true
		}
	}
	// JSON-RPC logIndex is the position in the whole block, not the receipt.
	// Normalize receipt order without sorting or modifying the caller's data.
	// This detects internal holes and position inversions; detecting a provider
	// dropping an entire trailing suffix still requires a receipts-root proof or
	// an independent source, which this check does not claim to provide.
	var next uint64
	for _, r := range ordered {
		if r == nil {
			return errors.New("INCOMPLETE_RECEIPTS")
		}
		for _, l := range r.Logs {
			if ctx.Err() != nil {
				return errors.New("RPC_DEADLINE")
			}
			index, _ := canonicalIndex(l.Index) // validated above
			if index != next {
				return errors.New("LOG_INDEX_GAP")
			}
			next++
		}
	}
	return nil
}

func validateReceiptPosition(ctx context.Context, block RawBlock, receipt *Receipt, index uint64) error {
	if receipt.TxIndex != fmt.Sprintf("0x%x", index) || receipt.TxHash != block.Transactions[index] || receipt.BlockHash != block.Hash {
		return errors.New("RECEIPT_IDENTITY")
	}
	if receipt.BlockNumber != "" && receipt.BlockNumber != block.Number {
		return errors.New("RECEIPT_BLOCK_NUMBER")
	}
	if receipt.Logs == nil {
		return errors.New("RECEIPT_LOGS_MISSING")
	}
	for _, log := range receipt.Logs {
		if ctx.Err() != nil {
			return errors.New("RPC_DEADLINE")
		}
		if log.BlockHash != block.Hash || log.TxHash != receipt.TxHash || log.TxIndex != receipt.TxIndex || log.Removed {
			return errors.New("LOG_IDENTITY")
		}
		if log.BlockNumber != "" && log.BlockNumber != block.Number {
			return errors.New("LOG_BLOCK_NUMBER")
		}
		if err := validateReceiptLogEncoding(log); err != nil {
			return err
		}
		if _, err := canonicalIndex(log.Index); err != nil {
			return errors.New("LOG_INDEX")
		}
	}
	return nil
}
func (a *Adapter) Block(ctx context.Context, tag string) (RawBlock, error) {
	return a.readBlock(ctx, tag, false)
}

func (a *Adapter) readBlock(ctx context.Context, tag string, requireReference bool) (RawBlock, error) {
	if !strings.HasPrefix(tag, "0x") {
		return a.blockByNumber(ctx, tag, requireReference)
	}
	height, err := quantity(tag)
	if err != nil {
		return RawBlock{}, err
	}
	block, err := a.blockByNumber(ctx, tag, requireReference)
	if err != nil {
		return block, err
	}
	observed, err := quantity(block.Number)
	if err != nil || observed != height {
		return RawBlock{}, rpc.ErrBlockHeightMismatch
	}
	return block, nil
}

func (a *Adapter) blockByNumber(ctx context.Context, tag string, requireReference bool) (RawBlock, error) {
	if a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		return a.nativeRuntimeBlock(ctx, tag)
	}
	if a.Chain.BlockIntegrity == ChainBodyCommitmentsV1 {
		return a.ReadChainCommittedBlock(ctx, tag)
	}
	if a.Chain.BlockIntegrity != "" {
		return a.ethereumBlock(ctx, tag)
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	checkFreshness := a.OnlineMaxAgeMS > 0 && movingHeadTag(tag)
	b, providerID, err := a.plainBlock(ctx, tag, requireReference || checkFreshness)
	if err != nil || !checkFreshness {
		return b, err
	}
	ref, err := blockReference(a.Chain.Key, b)
	if err != nil {
		return b, err
	}
	err = bootstrap.CheckTimestampMS(ref.TimestampMS, uint64(time.Now().UnixMilli()), a.OnlineMaxAgeMS)
	if err != bootstrap.ErrBaselineTooOld {
		return b, err
	}
	return a.selectFreshPlainHead(ctx, tag, providerID, ref)
}

func (a *Adapter) plainBlock(ctx context.Context, tag string, requireReference bool) (RawBlock, string, error) {
	var b RawBlock
	providerID, e := rpc.CallValidated(ctx, a.Client, "eth_getBlockByNumber", []any{tag, false}, &b, func(candidate *RawBlock) error {
		if candidate.Hash == "" || candidate.ParentHash == "" {
			return errors.New("BLOCK_IDENTITY")
		}
		if candidate.StateRoot != "" && !receiptHex(candidate.StateRoot, 32) {
			return errors.New("BLOCK_STATE_ROOT")
		}
		if requireReference {
			if _, err := blockReference(a.Chain.Key, *candidate); err != nil {
				return err
			}
		}
		for _, p := range a.Chain.Pools {
			if p.Protocol == domain.ManagedV2Protocol || p.Protocol == domain.ManagedV2ScheduledProtocol || p.Protocol == domain.ManagedV2BptProtocol || p.Protocol == domain.ManagedV2BreakerProtocol {
				if err := validateManagedV2Header(*candidate); err != nil {
					return err
				}
				break
			}
			if p.Protocol == domain.V2CompleteProtocol {
				if err := validateV2CompleteHeader(*candidate); err != nil {
					return err
				}
				break
			}
		}
		// Preserve absent/null transaction arrays for explicit layout rejection.
		if candidate.Transactions != nil {
			*candidate = canonicalReceiptBlock(*candidate)
		}
		if err := validateBlockTransactions(*candidate); err != nil {
			return err
		}
		return checkBlockReference(ctx, a.Chain.Key, *candidate)
	})
	return b, providerID, e
}
func (a *Adapter) ReadState(ctx context.Context, tag string, complete bool) (domain.BlockRef, []domain.Pool, error) {
	b, p, _, e := a.readState(ctx, tag, complete, nil, nil)
	return b, p, e
}

// ReadBaselineState also reports the index in Chain.Pools of a blocking
// read, or -1 for a successful read or a failure outside an individual pool.
// Keep diagnostics separate from the original error (including sentinels).
func (a *Adapter) ReadBaselineState(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, int, error) {
	return a.ReadBaselineStateFrom(ctx, tag, nil)
}

// Cross-block verification always runs on the freshly read terminal state.
// Only an exact block match can supply the pool image directly.
type BaselineLookup struct {
	SameBlock func(context.Context, domain.BlockRef) []domain.Pool
	Align     func(context.Context, domain.BlockRef, []domain.Pool, []Receipt) error
}

// The committed-state option is evaluated only after acquiring the native
// block, receipt and origin witnesses. It must match this exact block. All
// post-state validation and canonical rechecks remain mandatory.
func (a *Adapter) ReadBaselineStateFrom(ctx context.Context, tag string, committed *BaselineLookup) (domain.BlockRef, []domain.Pool, int, error) {
	failed := -1
	b, p, _, err := a.readStateFrom(ctx, tag, false, nil, &failed, committed)
	return b, p, failed, err
}

// ReadCatalogCandidateState distinguishes an uninitialized V3 pool from an
// invalid quote state after qualifying the candidate and its fixed block.
func (a *Adapter) ReadCatalogCandidateState(ctx context.Context, tag string, tickSpacing int32) (domain.BlockRef, []domain.Pool, error) {
	return a.ReadState(context.WithValue(ctx, v3CatalogCandidateKey{}, tickSpacing), tag, false)
}

// ReadStateWithRoot returns the state root retained by the final anchor check.
func (a *Adapter) ReadStateWithRoot(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, string, error) {
	var root string
	b, p, _, e := a.readState(ctx, tag, false, &root, nil)
	return b, p, root, e
}
func (a *Adapter) ReadComplete(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, []domain.SwapFact, error) {
	block, pools, facts, err := a.ReadCompleteFacts(ctx, tag)
	return block, pools, facts.Swaps, err
}

func (a *Adapter) ReadCompleteFacts(ctx context.Context, tag string) (domain.BlockRef, []domain.Pool, domain.FactBlock, error) {
	return a.readState(ctx, tag, true, nil, nil)
}

var (
	ErrCommittedReceiptAnchor = errors.New("COMMITTED_RECEIPT_ANCHOR_MISMATCH")
	ErrCommittedReceiptLimit  = errors.New("COMMITTED_RECEIPT_LIMIT")
)

// ReadCommittedReceipts recovers receipt evidence for an already committed
// owner-journal block. It verifies the opening block, qualified receipt set
// and final canonical anchor. Only the original state publication needs
// current online origin and pool-state qualification.
func (a *Adapter) ReadCommittedReceipts(ctx context.Context, expected domain.BlockRef, maxReceipts int) (RawBlock, []Receipt, error) {
	if expected.ChainKey != a.Chain.Key || !receiptHex(expected.Hash, 32) || !receiptHex(expected.ParentHash, 32) {
		return RawBlock{}, nil, ErrCommittedReceiptAnchor
	}
	if maxReceipts <= 0 {
		return RawBlock{}, nil, ErrCommittedReceiptLimit
	}
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	ctx = WithPinnedBlockReference(ctx, expected)
	block, err := a.readBlock(ctx, fmt.Sprintf("0x%x", expected.Number), true)
	if err != nil {
		if errors.Is(err, ErrPinnedBlockMismatch) {
			return RawBlock{}, nil, errors.Join(ErrCommittedReceiptAnchor, err)
		}
		return RawBlock{}, nil, err
	}
	if observed, err := blockReference(a.Chain.Key, block); err != nil || observed != expected {
		return RawBlock{}, nil, ErrCommittedReceiptAnchor
	}
	if len(block.Transactions) > maxReceipts {
		return RawBlock{}, nil, ErrCommittedReceiptLimit
	}
	block, receipts, err := a.ReadQualifiedReceipts(ctx, block, false)
	if err != nil {
		return RawBlock{}, nil, err
	}
	if err = a.RecheckQualifiedBlock(ctx, block); err != nil {
		return RawBlock{}, nil, err
	}
	return block, receipts, nil
}

func (a *Adapter) readState(ctx context.Context, tag string, completeBlock bool, stateRoot *string, failedPool *int) (domain.BlockRef, []domain.Pool, domain.FactBlock, error) {
	return a.readStateFrom(ctx, tag, completeBlock, stateRoot, failedPool, nil)
}

func (a *Adapter) readStateFrom(ctx context.Context, tag string, completeBlock bool, stateRoot *string, failedPool *int, committed *BaselineLookup) (domain.BlockRef, []domain.Pool, domain.FactBlock, error) {
	ctx, cancel := context.WithTimeout(ctx, a.Client.HTTP.Timeout)
	defer cancel()
	b, e := a.readBlock(ctx, tag, true)
	if e != nil {
		return domain.BlockRef{}, nil, domain.FactBlock{}, e
	}
	ref, e := blockReference(a.Chain.Key, b)
	if e != nil {
		return domain.BlockRef{}, nil, domain.FactBlock{}, e
	}
	checkFreshness := a.OnlineMaxAgeMS > 0 && movingHeadTag(tag)
	if checkFreshness {
		if e := bootstrap.CheckTimestampMS(ref.TimestampMS, uint64(time.Now().UnixMilli()), a.OnlineMaxAgeMS); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	facts := domain.FactBlock{Block: ref, Swaps: []domain.SwapFact{}}
	var completedReceipts []Receipt
	checkReceiptState := completeBlock || a.Chain.BlockIntegrity == ChainNativeCommitmentsV2
	if checkReceiptState {
		var receipts []Receipt
		b, receipts, e = a.ReadQualifiedReceipts(ctx, b, true)
		if e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
		completedReceipts = receipts
		if completeBlock {
			version := swapDecoderVersion(a.Chain) + domain.CLSwapStateDecoderSuffix + domain.CLInitializationDecoderSuffix
			facts, e = decodeBlockFacts(ctx, ref, receipts, a.Chain.Pools, version)
			if e != nil {
				return ref, nil, domain.FactBlock{}, e
			}
		}
	}

	var checkOriginAge func() error
	if a.Chain.OPOrigin != nil {
		checkOriginAge, e = a.verifyOnlineOPOrigin(ctx, b, time.Now)
		if e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	var pools []domain.Pool
	if committed != nil && committed.SameBlock != nil {
		pools = committed.SameBlock(ctx, ref)
	}
	fromSnapshot := pools != nil
	index := -1
	var stateErr error
	if pools == nil {
		pools, index, stateErr = a.readPoolsAt(ctx, b, ref)
	} else if b.nativeSession != nil {
		if _, err := a.nativeStateReader(ctx, b); err != nil {
			return ref, nil, domain.FactBlock{}, err
		}
		for _, pool := range pools {
			raw, err := json.Marshal(pool)
			if err != nil {
				return ref, nil, domain.FactBlock{}, err
			}
			if err := b.nativeSession.retainPool(raw); err != nil {
				return ref, nil, domain.FactBlock{}, err
			}
		}
	}
	if stateErr != nil && !errors.Is(stateErr, ErrV3PoolUninitialized) {
		if failedPool != nil {
			*failedPool = index
		}
		return ref, nil, domain.FactBlock{}, stateErr
	}
	if stateErr != nil && len(a.Chain.Pools) == 1 {
		for _, log := range qualifiedLogStream(completedReceipts) {
			if strings.EqualFold(log.Address, a.Chain.Pools[0].ID) && len(log.Topics) != 0 && strings.EqualFold(log.Topics[0], v3InitializeTopic) {
				return ref, nil, domain.FactBlock{}, errors.New("V3_CANDIDATE_INITIALIZATION_CONFLICT")
			}
		}
	}
	if stateErr == nil && checkReceiptState {
		logs := qualifiedLogStream(completedReceipts)
		if e = verifyPairReserveEvents(ctx, logs, pools); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
		if e = verifyV3PriceEvents(ctx, logs, pools); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
		if e = verifyLFJActiveBin(ctx, logs, pools); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
		if a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
			window := []domain.FactBlock{facts}
			if e = a.verifySingletonSnapshots(ctx, window, [][]Receipt{completedReceipts}, pools, completeBlock); e != nil {
				return ref, nil, domain.FactBlock{}, e
			}
			if completeBlock {
				if e = attachNativeV3ReceiptWitness(ctx, window, [][]Receipt{completedReceipts}, pools); e != nil {
					return ref, nil, domain.FactBlock{}, e
				}
			}
			facts = window[0]
		}
		liquidity := facts.Liquidity
		if !completeBlock {
			liquidity, e = DecodeTridentLiquidityFacts(ctx, ref, completedReceipts, a.Chain.Pools)
			if e != nil {
				return ref, nil, domain.FactBlock{}, e
			}
		}
		if e = verifyTridentReserveEvents([]domain.FactBlock{{Liquidity: liquidity}}, pools); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	if stateErr == nil && !fromSnapshot && committed != nil && committed.Align != nil && a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 {
		if b.NativeCoverage != nil && b.NativeCoverage.RequireWholeBlockEvents() == nil &&
			b.NativeCoverage.WindowStart == ref.Number && b.NativeCoverage.WindowEnd == ref.Number {
			if e = committed.Align(ctx, ref, pools, completedReceipts); e != nil {
				return ref, nil, domain.FactBlock{}, e
			}
		}
	}
	// The anchor must still be canonical after all state calls; unsupported EIP-1898 is a hard failure.
	check, e := a.recheckBlock(ctx, b)
	if e != nil {
		return ref, nil, domain.FactBlock{}, e
	}
	if !sameReceiptAnchor(b, check) {
		return ref, nil, domain.FactBlock{}, errors.New("ANCHOR_REORGED")
	}
	if checkOriginAge != nil {
		if e = checkOriginAge(); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	if checkFreshness {
		if e = bootstrap.CheckTimestampMS(ref.TimestampMS, uint64(time.Now().UnixMilli()), a.OnlineMaxAgeMS); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	if stateErr != nil {
		if e = ctx.Err(); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
		if failedPool != nil {
			*failedPool = index
		}
		return ref, nil, domain.FactBlock{}, stateErr
	}
	if completeBlock && a.OnComplete != nil {
		if ctx.Err() != nil {
			return ref, nil, domain.FactBlock{}, ctx.Err()
		}
		if e = a.OnComplete(ctx, b, completedReceipts); e != nil {
			return ref, nil, domain.FactBlock{}, e
		}
	}
	if e = ctx.Err(); e != nil {
		return ref, nil, domain.FactBlock{}, e
	}
	recordNativeRPCBodySource(ctx, ref, check.NativeBodyProof)
	if stateRoot != nil {
		*stateRoot = b.StateRoot
		if b.CurrentStateAnchor != nil {
			*stateRoot = b.CurrentStateAnchor.StateRoot
		}
	}
	return ref, pools, facts, nil
}

func (a *Adapter) readPoolsAt(ctx context.Context, b RawBlock, ref domain.BlockRef) ([]domain.Pool, int, error) {
	observed, e := blockReference(a.Chain.Key, b)
	if e != nil {
		return nil, -1, e
	}
	if observed != ref {
		return nil, -1, errors.New("POOL_STATE_BLOCK_BINDING")
	}
	stateReader, e := a.nativeStateReader(ctx, b)
	if e != nil {
		return nil, -1, e
	}
	pools := make([]domain.Pool, 0, len(a.Chain.Pools))
	remainingPoolBytes := a.Client.MaxBytes
	anchor := map[string]any{"blockHash": b.Hash, "requireCanonical": true}
	for index, p := range a.Chain.Pools {
		profile, ok := domain.Protocol(p.Protocol)
		if !ok {
			return nil, index, errors.New("PROTOCOL_UNSUPPORTED")
		}
		var pool domain.Pool
		if p.Protocol == domain.TridentProtocol {
			v := p.TridentConstantProduct
			if v == nil || v.TWAP == nil || len(v.ExpectedTokenCodeSHA256) != 2 || p.FeeNumerator > domain.TridentFeeDenominator {
				return nil, index, errors.New("TRIDENT_CONFIG_REQUIRED")
			}
			var implementations [2]*domain.TridentContractIdentity
			copy(implementations[:], v.TokenImplementations)
			stateRoot := b.StateRoot
			if b.CurrentStateAnchor != nil {
				stateRoot = b.CurrentStateAnchor.StateRoot
			}
			observed, err := stateReader.ReadTridentConstantProduct(ctx, TridentConstantProductRead{
				Pool: p.ID, PoolCode: v.ExpectedPoolCodeSHA256, Factory: v.Factory.Address, FactoryCode: v.Factory.CodeSHA256,
				MasterDeployer: v.MasterDeployer.Address, MasterDeployerCode: v.MasterDeployer.CodeSHA256,
				BentoBox: v.BentoBox.Address, BentoBoxCode: v.BentoBox.CodeSHA256, Tokens: [2]string{p.Token0, p.Token1},
				TokenCode: [2]string(v.ExpectedTokenCodeSHA256), TokenImplementations: implementations, Fee: uint32(p.FeeNumerator), TWAP: *v.TWAP,
				ExpectedStateRoot: stateRoot,
			}, ref)
			e = err
			if e == nil {
				pool = domain.Pool{TridentConstantProduct: &observed, ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol,
					Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: p.FeeNumerator,
					FeeDenominator: domain.TridentFeeDenominator, AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard"}
				e = pool.Validate()
			}
		} else if profile.Family == "infinity-bin" {
			pool, e = stateReader.readInfinityBin(ctx, p, anchor, ref)
		} else if profile.Family == "singleton-advanced" {
			v := p.SingletonAdvanced
			if v == nil {
				return nil, index, errors.New("SINGLETON_ADVANCED_CONFIG_REQUIRED")
			}
			state := v.StateAt(b.Hash)
			observed, err := stateReader.ReadSingletonAdvanced(ctx, SingletonAdvancedReadConfig{State: state, TickWordRadius: v.TickWordRadius, MaxInitializedTicks: v.MaxInitializedTicks, MaxSteps: v.MaxSteps})
			e = err
			if e == nil {
				pool = domain.Pool{SingletonAdvanced: &observed, ChainKey: a.Chain.Key, PoolID: p.ID, Protocol: p.Protocol, Token0: p.Token0, Token1: p.Token1, Reserve0: "0", Reserve1: "0", FeeNumerator: uint64(observed.Snapshot.LPFee), FeeDenominator: 1000000, AdapterVersion: profile.AdapterVersion, TokenBehavior: "standard"}
				e = pool.Validate()
			}
		} else if p.Protocol == domain.PancakeBscLmProtocol {
			pool, e = stateReader.readPancakeBscLm(ctx, p, anchor, ref)
			if a.Chain.PancakeBscLmStateProof {
				if e == nil {
					e = a.verifyNativePancakeBscLm(ctx, stateReader, b, pool)
				} else if p.PancakeBscLm != nil {
					e = a.verifyNativePancakeLmChange(ctx, stateReader, b, p.ID, p.PancakeBscLm.Ledger.ExpectedCodeSHA256, e)
				}
			}
		} else if p.Protocol == domain.PancakeLmProtocol {
			pool, e = stateReader.readPancakeLm(ctx, p, anchor, ref)
		} else if p.Protocol == domain.SlipstreamContextProtocol {
			var proof *slipstreamStateProof
			if a.Chain.SlipstreamStateProof {
				proof = &slipstreamStateProof{accountProofBatch: accountProofBatch{adapter: a, block: b, ctx: ctx}}
			}
			pool, e = stateReader.readSlipstreamContext(ctx, p, anchor, ref, proof)
			if e == nil && proof != nil {
				e = a.verifyNativeSlipstreamState(ctx, stateReader, b, pool, proof)
			}
		} else if p.Protocol == domain.LfjProtocol && a.Chain.LFJV21StateProof {
			pool, e = a.readNativeLfjState(ctx, stateReader, b, ref, p)
		} else if p.Protocol == domain.LfjProtocol {
			pool, e = stateReader.readLfj(ctx, p, anchor, ref)
		} else if p.Protocol == "curve-metausd-direct" {
			pool, e = stateReader.readCurveMeta(ctx, p, anchor, ref)
		} else if p.Protocol == "curve-crypto2-full" || p.Protocol == "curve-crypto2-ramp" {
			pool, e = stateReader.readCurveCrypto(ctx, p, anchor, ref)
		} else if p.Protocol == "curve-stableswap-ng" {
			pool, e = stateReader.readCurveNG(ctx, p, anchor, ref)
		} else if p.Protocol == domain.ManagedV2Protocol || p.Protocol == domain.ManagedV2ScheduledProtocol || p.Protocol == domain.ManagedV2BptProtocol || p.Protocol == domain.ManagedV2BreakerProtocol {
			pool, e = stateReader.readManagedV2(ctx, p, anchor, ref)
		} else if profile.Family == "multi" {
			pool, e = stateReader.readMultiAsset(ctx, p, anchor, ref)
		} else if profile.Family == "singleton" {
			pool, e = stateReader.readSingletonCL(ctx, p, anchor)
		} else if profile.Family == "weighted" {
			pool, e = stateReader.readWeighted(ctx, p, anchor, ref.Number)
		} else if a.Chain.OPStackV2StateProof && profile.Family == "aero" {
			pool, e = a.readOPStackV2State(ctx, b, p, profile)
		} else if profile.Family == "aero" || profile.Family == "curve" || profile.Family == "balancer" {
			pool, e = stateReader.readStable(ctx, p, anchor)
		} else if profile.Family == "v3" {
			pool, e = stateReader.readV3Context(ctx, p, anchor, v3ReadContext{height: ref.Number, bankUnixTimestamp: ref.TimestampMS / 1000})
			needsProof := (a.Chain.UniswapV3StateProof && p.Protocol == "uniswap-v3") ||
				((a.Chain.PancakeV3StateProof || a.Chain.PancakeBscLmStateProof) && p.Protocol == "pancake-v3")
			if needsProof && (e == nil || errors.Is(e, ErrV3PoolUninitialized)) {
				if proofErr := a.verifyNativeV3State(ctx, stateReader, b, pool, errors.Is(e, ErrV3PoolUninitialized)); proofErr != nil {
					e = proofErr
				}
			} else if e != nil && a.Chain.PancakeBscLmStateProof && p.Protocol == "pancake-v3" && p.V3 != nil {
				e = a.verifyNativePancakeLmChange(ctx, stateReader, b, p.ID, p.V3.ExpectedCodeSHA256, e)
			}
			if e == nil && a.Chain.SlipstreamStateProof && p.Protocol == "aerodrome-slipstream" {
				e = a.verifyNativeSlipstreamState(ctx, stateReader, b, pool, nil)
			}
		} else if p.Protocol == domain.V2CompleteProtocol {
			pool, e = stateReader.readV2Complete(ctx, p, anchor, ref)
			if e == nil {
				e = a.verifyNativeV2CompleteState(ctx, stateReader, b, pool)
			}
		} else if (a.Chain.UniswapV2StateProof && p.Protocol == "uniswap-v2") ||
			(a.Chain.PancakeV2StateProof && p.Protocol == "pancake-v2") ||
			(a.Chain.SushiV2StateProof && p.Protocol == "sushiswap-v2") {
			pool, e = a.readNativeV2State(ctx, stateReader, b, p, profile)
		} else {
			pool, e = stateReader.readV2(ctx, p, anchor)
		}
		if e == nil && a.Chain.OPStackV2RawBalances && profile.Family == "aero" {
			e = stateReader.readOPStackV2RawBalances(ctx, anchor, &pool)
		}
		if e != nil {
			if b.nativeSession != nil {
				e = b.nativeSession.stateReadError(e)
			}
			return nil, index, e
		}
		encoded, err := json.Marshal(pool)
		if err != nil {
			return nil, index, err
		}
		if len(encoded) > remainingPoolBytes-256 {
			return nil, index, errors.New("POOL_STATE_BUDGET")
		}
		remainingPoolBytes -= len(encoded) + 256
		if b.nativeSession != nil {
			if err = b.nativeSession.retainPool(encoded); err != nil {
				return nil, index, err
			}
		}
		pools = append(pools, pool)
	}
	return pools, -1, nil
}

func (a *Adapter) ConfirmBlock(ctx context.Context, block domain.BlockRef) error {
	return a.Client.ConfirmEVMBlockAtTime(ctx, block.Number, block.Hash, block.ParentHash, block.TimestampMS)
}

// checkedEVMTimestampMS bounds the source seconds before multiplying. Testing
// the resulting milliseconds for alignment cannot detect an overflow that wraps
// to another multiple of 1000 (for example, (2^61 + 1) seconds wraps to 1000ms).
func checkedEVMTimestampMS(encoded string) (uint64, error) {
	seconds, e := quantity(encoded)
	if e != nil || seconds > ^uint64(0)/1000 {
		return 0, errors.New("TIMESTAMP_INVALID")
	}
	return seconds * 1000, nil
}

// Both state and header readers construct their clock through this conversion.
// Block deliberately retains the raw timestamp for receipt-only reads.
func blockReference(chain string, b RawBlock) (domain.BlockRef, error) {
	number, e := quantity(b.Number)
	if e != nil {
		return domain.BlockRef{}, e
	}
	timestampMS, e := checkedEVMTimestampMS(b.Timestamp)
	if e != nil {
		return domain.BlockRef{}, e
	}
	ref := domain.BlockRef{ChainKey: chain, Number: number, Hash: b.Hash, ParentHash: b.ParentHash, TimestampMS: timestampMS}
	return ref, nil
}
func (a *Adapter) Header(ctx context.Context, tag string) (domain.BlockRef, error) {
	if a.Chain.Key == "evm:43114" && a.Chain.BlockIntegrity == ChainNativeCommitmentsV2 && tag == "finalized" {
		return a.avalancheFinalizedHeader(ctx)
	}
	b, e := a.readBlock(ctx, tag, true)
	if e != nil {
		return domain.BlockRef{}, e
	}
	return blockReference(a.Chain.Key, b)
}

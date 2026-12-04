package evm

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"math/big"
	"strings"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

// TridentConstantProductRead binds the b4f1e3bd pool, its factory and the
// BentoBox deployment to explicitly configured runtime digests.
type TridentConstantProductRead struct {
	Pool, Factory, MasterDeployer, BentoBox                 string
	PoolCode, FactoryCode, MasterDeployerCode, BentoBoxCode string
	TokenImplementations                                    [2]*domain.TridentContractIdentity
	Tokens, TokenCode                                       [2]string
	Fee                                                     uint32
	TWAP                                                    bool
	ExpectedStateRoot                                       string
}

// ReadTridentConstantProduct collects the share ledger and exit liquidity at
// the canonical block. All code bindings and reads use the same hash selector.
func (a *Adapter) ReadTridentConstantProduct(ctx context.Context, request TridentConstantProductRead, block domain.BlockRef) (domain.TridentState, error) {
	state := domain.TridentState{
		PoolCodeSHA256: request.PoolCode,
		Factory:        domain.TridentContractIdentity{Address: request.Factory, CodeSHA256: request.FactoryCode},
		MasterDeployer: domain.TridentContractIdentity{Address: request.MasterDeployer, CodeSHA256: request.MasterDeployerCode},
		BentoBox:       domain.TridentContractIdentity{Address: request.BentoBox, CodeSHA256: request.BentoBoxCode},
		Fee:            request.Fee, TWAP: request.TWAP, BlockHash: block.Hash, TimestampMS: block.TimestampMS,
	}
	if block.ChainKey != a.Chain.Key || !singletonHex(block.Hash, 32) || request.Fee > 10_000 || request.Tokens[0] >= request.Tokens[1] {
		return state, errors.New("TRIDENT_BLOCK_OR_CONFIG")
	}
	anchor := map[string]any{"blockHash": block.Hash, "requireCanonical": true}
	seen := make(map[string]bool)
	var tokenRuntime [2][]byte
	for _, contract := range []struct{ address, digest string }{
		{request.Pool, request.PoolCode}, {request.Factory, request.FactoryCode},
		{request.MasterDeployer, request.MasterDeployerCode}, {request.BentoBox, request.BentoBoxCode},
		{request.Tokens[0], request.TokenCode[0]}, {request.Tokens[1], request.TokenCode[1]},
	} {
		if domain.ValidateEVMIdentity(contract.address, contract.digest) != nil || contract.address == domain.SingletonZeroAddress || seen[contract.address] {
			return state, errors.New("TRIDENT_CONTRACT_IDENTITY")
		}
		seen[contract.address] = true
		code, err := a.verifyCode(ctx, contract.address, contract.digest, anchor)
		if err != nil {
			return state, err
		}
		if isStandardClone(code) {
			return state, errors.New("TRIDENT_CONTRACT_PROXY")
		}
		for i, token := range request.Tokens {
			if contract.address == token {
				tokenRuntime[i] = code
			}
		}
	}
	for i, token := range request.Tokens {
		if err := a.verifyTridentTokenImplementation(ctx, block, anchor, token, request.TokenCode[i], tokenRuntime[i], request.TokenImplementations[i], request.ExpectedStateRoot); err != nil {
			return state, err
		}
	}

	call := func(to, signature, args string, words int) ([]byte, error) {
		return a.stableCall(ctx, to, singletonSelector(signature)+args, anchor, words)
	}
	scalar := func(to, signature, args string, bits int) (*big.Int, error) {
		raw, err := call(to, signature, args, 1)
		if err != nil {
			return nil, err
		}
		return wordUint(raw, bits)
	}
	addressArg := func(address string) string { return strings.Repeat("0", 24) + address[2:] }
	word := func(value uint32) string { return fmt.Sprintf("%064x", value) }
	twap := uint32(0)
	if request.TWAP {
		twap = 1
	}
	deployedArgs := addressArg(request.Tokens[0]) + addressArg(request.Tokens[1]) + word(request.Fee) + word(twap)
	creationHash, err := call(request.Factory, "bytecodeHash()", "", 1)
	if err != nil {
		return state, err
	}
	encoded, err := hex.DecodeString(deployedArgs)
	if err != nil || bytes.Equal(creationHash, make([]byte, 32)) {
		return state, errors.New("TRIDENT_FACTORY_CREATION_HASH")
	}
	expectedPool := crypto.CreateAddress2(common.HexToAddress(request.Factory), crypto.Keccak256Hash(encoded), creationHash)
	if strings.ToLower(expectedPool.Hex()) != request.Pool {
		return state, errors.New("TRIDENT_FACTORY_CREATE2_MISMATCH")
	}
	for _, read := range []struct{ contract, signature, args, expected string }{
		{request.Pool, "token0()", "", request.Tokens[0]}, {request.Pool, "token1()", "", request.Tokens[1]},
		{request.Pool, "bento()", "", request.BentoBox}, {request.Pool, "masterDeployer()", "", request.MasterDeployer},
		{request.MasterDeployer, "bento()", "", request.BentoBox},
		{request.Factory, "masterDeployer()", "", request.MasterDeployer},
		{request.Factory, "calculatePoolAddress(address,address,uint256,bool)", deployedArgs, request.Pool},
	} {
		observed, err := scalar(read.contract, read.signature, read.args, 160)
		if err != nil {
			return state, err
		}
		if fmt.Sprintf("0x%040x", observed) != read.expected {
			return state, errors.New("TRIDENT_POOL_BINDING")
		}
	}
	registered, err := scalar(request.MasterDeployer, "pools(address)", addressArg(request.Pool), 1)
	if err != nil {
		return state, err
	}
	if registered.Sign() == 0 {
		return state, errors.New("TRIDENT_POOL_UNREGISTERED")
	}
	identifier, err := call(request.Pool, "poolIdentifier()", "", 1)
	if err != nil {
		return state, err
	}
	if !bytes.Equal(bytes.TrimRight(identifier, "\x00"), []byte("Trident:ConstantProduct")) {
		return state, errors.New("TRIDENT_POOL_IDENTIFIER")
	}
	fee, err := scalar(request.Pool, "swapFee()", "", 16)
	if err != nil {
		return state, err
	}
	if fee.Uint64() != uint64(request.Fee) {
		return state, errors.New("TRIDENT_POOL_FEE")
	}
	reserves, err := call(request.Pool, "getReserves()", "", 3)
	if err != nil {
		return state, err
	}
	last, err := wordUint(reserves[64:96], 32)
	if err != nil {
		return state, err
	}
	state.BlockTimestampLast = uint32(last.Uint64())
	for i, token := range request.Tokens {
		reserve, err := wordUint(reserves[i*32:(i+1)*32], 112)
		if err != nil {
			return state, err
		}
		cumulative, err := scalar(request.Pool, fmt.Sprintf("price%dCumulativeLast()", i), "", 256)
		if err != nil {
			return state, err
		}
		share, err := scalar(request.BentoBox, "balanceOf(address,address)", addressArg(token)+addressArg(request.Pool), 128)
		if err != nil {
			return state, err
		}
		totals, err := call(request.BentoBox, "totals(address)", addressArg(token), 2)
		if err != nil {
			return state, err
		}
		elastic, err := wordUint(totals[:32], 128)
		if err != nil {
			return state, err
		}
		base, err := wordUint(totals[32:], 128)
		if err != nil {
			return state, err
		}
		liquid, err := scalar(token, "balanceOf(address)", addressArg(request.BentoBox), 128)
		if err != nil {
			return state, err
		}
		if reserve.Sign() == 0 || reserve.Cmp(share) > 0 || share.Cmp(base) > 0 || elastic.Sign() == 0 ||
			(!request.TWAP && (state.BlockTimestampLast != 0 || cumulative.Sign() != 0)) {
			return state, errors.New("TRIDENT_SHARE_STATE")
		}
		state.Tokens[i] = domain.TridentBentoTokenState{
			TokenCodeSHA256: request.TokenCode[i], ReserveShares: domain.Amount(reserve.String()),
			BalanceShares: domain.Amount(share.String()), PriceCumulativeLast: domain.Amount(cumulative.String()),
			Elastic: domain.Amount(elastic.String()), Base: domain.Amount(base.String()), LiquidBalance: domain.Amount(liquid.String()),
		}
		if request.TokenImplementations[i] != nil {
			identity := *request.TokenImplementations[i]
			state.Tokens[i].Implementation = &identity
		}
	}
	return state, nil
}

func (a *Adapter) verifyTridentTokenImplementation(ctx context.Context, block domain.BlockRef, anchor map[string]any, token, digest string, runtime []byte, expected *domain.TridentContractIdentity, expectedStateRoot string) error {
	// The pinned runtime reads this slot both for implementation() and for
	// the delegatecall target. Its legacy implementation slot is still populated.
	const implementationSlot = domain.TridentPolygonUSDCEImplementationSlot
	if block.ChainKey != "evm:137" || token != domain.TridentPolygonUSDCE {
		if expected != nil {
			return errors.New("TRIDENT_TOKEN_PROXY_UNSUPPORTED")
		}
		return nil
	}
	if digest != domain.TridentPolygonUSDCEProxyCode || expected == nil || expected.Address == token || expected.Address == domain.SingletonZeroAddress ||
		domain.ValidateEVMIdentity(expected.Address, expected.CodeSHA256) != nil {
		return errors.New("TRIDENT_TOKEN_PROXY_BINDING")
	}
	proofAnchor, err := a.observedTridentStateAnchor(ctx, block, expectedStateRoot)
	if err != nil {
		return err
	}
	proofRead := a.newTridentProofRead(2)
	proxy, err := a.readTridentAccountProof(ctx, proofAnchor, token, runtime, []string{implementationSlot}, &proofRead)
	if err != nil {
		return err
	}
	getter, err := a.stableCall(ctx, token, singletonSelector("implementation()"), anchor, 1)
	if err != nil {
		return err
	}
	want := "0x" + strings.Repeat("0", 24) + expected.Address[2:]
	slot := proxy.StorageValues[implementationSlot]
	observed, ok := new(big.Int).SetString(strings.TrimPrefix(slot, "0x"), 16)
	if !ok || len(proxy.StorageValues) != 1 || observed.Cmp(new(big.Int).SetBytes(common.HexToAddress(expected.Address).Bytes())) != 0 ||
		"0x"+hex.EncodeToString(getter) != want {
		return errors.New("TRIDENT_TOKEN_IMPLEMENTATION_MISMATCH")
	}
	implementation, err := a.verifyCode(ctx, expected.Address, expected.CodeSHA256, anchor)
	if err != nil {
		return err
	}
	_, err = a.readTridentAccountProof(ctx, proofAnchor, expected.Address, implementation, []string{}, &proofRead)
	return err
}

func (a *Adapter) observedTridentStateAnchor(ctx context.Context, block domain.BlockRef, expectedStateRoot string) (ExecutionStateAnchor, error) {
	var raw json.RawMessage
	var root string
	height := fmt.Sprintf("0x%x", block.Number)
	_, err := rpc.CallValidated(ctx, a.Client, "eth_getBlockByHash", []any{block.Hash, false}, &raw, func(candidate *json.RawMessage) error {
		header, err := VerifyChainHeaderJSON(ctx, a.Chain.Key, *candidate)
		if err != nil {
			return err
		}
		timestamp, err := checkedEVMTimestampMS(header.Block.Timestamp)
		if err != nil || timestamp != block.TimestampMS || header.Block.Hash != block.Hash || header.Block.ParentHash != block.ParentHash ||
			header.Block.Number != height || header.SettledHeight != nil {
			return errors.New("TRIDENT_PROXY_PROOF_ANCHOR")
		}
		if expectedStateRoot != "" && !strings.EqualFold(header.StateRoot, expectedStateRoot) {
			return errors.New("TRIDENT_PROXY_PROOF_STATE_ROOT_MISMATCH")
		}
		root = header.StateRoot
		return nil
	})
	if err != nil {
		return ExecutionStateAnchor{}, err
	}
	// The verified header hash commits the state root for this block.
	return ExecutionStateAnchor{
		Height: block.Number, BlockHash: block.Hash, StateRoot: root,
		SettlingHeight: block.Number, SettlingHash: block.Hash,
		Authority: "hash-verified-header-state-root", AccountEncodingID: "ethereum-account-rlp/v1",
	}, nil
}

type tridentProofRead struct {
	budget   receiptProofBudget
	numbered bool
}

func (a *Adapter) newTridentProofRead(accounts int) tridentProofRead {
	maxBytes := accounts * min(a.Client.MaxBytes, 1<<20)
	if cfg := a.Chain.NativeProof; cfg != nil {
		maxBytes = min(maxBytes, cfg.MaxBytes)
	}
	return tridentProofRead{budget: receiptProofBudget{remaining: maxBytes}}
}

func (a *Adapter) readTridentAccountProof(ctx context.Context, anchor ExecutionStateAnchor, address string, runtime []byte, slots []string, read *tridentProofRead) (VerifiedAccountCommitment, error) {
	proof, err := a.readTridentProof(ctx, anchor, address, slots, read)
	if err != nil {
		return VerifiedAccountCommitment{}, err
	}
	if !proof.Exists || proof.CodeHash != crypto.Keccak256Hash(runtime).Hex() {
		return VerifiedAccountCommitment{}, errors.New("TRIDENT_ACCOUNT_PROOF_BINDING")
	}
	return proof, nil
}

func (a *Adapter) readTridentProof(ctx context.Context, anchor ExecutionStateAnchor, address string, slots []string, session *tridentProofRead) (VerifiedAccountCommitment, error) {
	var raw json.RawMessage
	var proof VerifiedAccountCommitment
	maxBytes := min(a.Client.MaxBytes, 1<<20, session.budget.remaining)
	if maxBytes <= 0 {
		return proof, errors.New("STATE_PROOF_BUDGET")
	}
	validate := func(candidate *json.RawMessage) error {
		verified, err := VerifyExecutionAccountProof(ctx, anchor, *candidate, maxBytes)
		if err != nil {
			return err
		}
		if verified.Address != address || len(verified.StorageValues) != len(slots) {
			return errors.New("TRIDENT_ACCOUNT_PROOF_BINDING")
		}
		for _, slot := range slots {
			if _, present := verified.StorageValues[slot]; !present {
				return errors.New("TRIDENT_ACCOUNT_PROOF_BINDING")
			}
		}
		proof = verified
		return nil
	}
	read := func(selector any) error {
		_, err := rpc.CallValidated(ctx, a.Client, "eth_getProof", []any{address, slots, selector}, &raw, validate)
		if err != nil {
			return err
		}
		return session.budget.charge(proof.proofBytesUsed)
	}
	if !session.numbered {
		err := read(map[string]any{"blockHash": anchor.BlockHash, "requireCanonical": true})
		if !numberedProofFallback(err) {
			return proof, err
		}
	}
	// Changing the transport selector keeps validation bound to the same root.
	err := read(fmt.Sprintf("0x%x", anchor.Height))
	if err != nil {
		return VerifiedAccountCommitment{}, err
	}
	session.numbered = true
	return proof, nil
}

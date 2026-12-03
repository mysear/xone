package evm

import (
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"slices"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/crypto"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
)

// Both pinned Avalanche LBPair runtimes put supply in slot 1, the bin
// reserve mapping in slot 7 and the three tree levels in slots 8 through 10.
const lfjNativeProofKeys = 48

func (a *Adapter) readNativeLfjState(ctx context.Context, reader *Adapter, block RawBlock, ref domain.BlockRef, p config.PoolConfig) (_ domain.Pool, err error) {
	first, ok := a.Chain.LFJV21ProofDeployment(p)
	height, heightErr := canonicalIndex(block.Number)
	s := block.nativeSession
	if !ok || heightErr != nil || height < first || s == nil || s.ctx != ctx || ref.Hash != block.Hash || ref.Number != height {
		return domain.Pool{}, errors.New("LFJ_STATE_PROOF_CONTEXT")
	}
	defer func() {
		s.mu.Lock()
		defer s.mu.Unlock()
		s.rejectOnError(&err)
	}()
	batch := accountProofBatch{adapter: a, block: block, ctx: ctx}
	v := p.Lfj
	key := lfjRegistryKey(p.Token0, p.Token1, v.BinStep)
	factory, err := batch.read(v.ExpectedFactory, []string{key})
	if err != nil {
		return domain.Pool{}, err
	}
	if err = verifyLfjProvenCode(ctx, reader, block.Hash, v.ExpectedFactoryCodeSHA256, factory.Account); err != nil {
		return domain.Pool{}, err
	}
	registration, err := factory.StorageValue(key)
	if err != nil {
		return domain.Pool{}, err
	}
	if !lfjRegistryMatches(common.HexToHash(registration), p.ID, v.BinStep) {
		return domain.Pool{}, errors.New("LFJ_STATE_PROOF_REGISTRY")
	}
	implementation, err := batch.read(v.ExpectedImplementation, nil)
	if err != nil {
		return domain.Pool{}, err
	}
	if err = verifyLfjProvenCode(ctx, reader, block.Hash, v.ExpectedImplementationCodeSHA256, implementation.Account); err != nil {
		return domain.Pool{}, err
	}
	clone, err := domain.LfjCloneRuntime(v.ExpectedImplementation, p.Token0, p.Token1, v.BinStep)
	if err != nil {
		return domain.Pool{}, err
	}
	sha := sha256.Sum256(clone)
	packed, err := batch.read(p.ID, []string{"0x3", "0x4", "0x5", "0x6", "0x8"})
	if err != nil {
		return domain.Pool{}, err
	}
	if !packed.Account.Exists || packed.Account.CodeHash != crypto.Keccak256Hash(clone).Hex() || hex.EncodeToString(sha[:]) != v.ExpectedCodeSHA256 {
		return domain.Pool{}, errors.New("LFJ_STATE_PROOF_CLONE")
	}
	values := make([]common.Hash, 0, 5)
	for _, key := range []string{"0x3", "0x4", "0x5", "0x6", "0x8"} {
		hexWord, err := packed.StorageValue(key)
		if err != nil {
			return domain.Pool{}, err
		}
		values = append(values, common.HexToHash(hexWord))
	}
	if values[0] != evmSlotWord(1) {
		return domain.Pool{}, errors.New("LFJ_REENTRANCY_STATE")
	}
	pool := assembleLfjPool(a.Chain.Key, p, ref, lfjWordAmount(values[1]), lfjWordAmount(values[2]), lfjWordAmount(values[3]))
	state := pool.Lfj
	state.Bins, err = batch.readLfjProvenBins(p.ID, values[4], int(v.MaxBins))
	if err != nil {
		return domain.Pool{}, err
	}
	state.OracleSamples, err = readLfjOracleSamples(state.Parameters, func(slot uint64) (domain.Amount, error) {
		key := evmSlotWord(slot).Hex()
		proof, err := batch.read(p.ID, []string{key})
		if err != nil {
			return "", err
		}
		value, err := proof.StorageValue(key)
		return lfjWordAmount(common.HexToHash(value)), err
	})
	if err != nil {
		return domain.Pool{}, err
	}
	if err = pool.Validate(); err != nil {
		return domain.Pool{}, err
	}
	if err = batch.verifyProvenTokenBalance(reader, p.Token0, p.ID, state.RawReserve0, v.ExpectedToken0CodeSHA256); err != nil {
		return domain.Pool{}, err
	}
	if err = batch.verifyProvenTokenBalance(reader, p.Token1, p.ID, state.RawReserve1, v.ExpectedToken1CodeSHA256); err != nil {
		return domain.Pool{}, err
	}
	return pool, nil
}

func verifyLfjProvenCode(ctx context.Context, reader *Adapter, blockHash, digest string, account VerifiedAccountCommitment) error {
	if !account.Exists {
		return errors.New("LFJ_STATE_PROOF_CODE")
	}
	code, err := reader.verifyCode(ctx, account.Address, digest, map[string]any{"blockHash": blockHash, "requireCanonical": true})
	if err != nil {
		return err
	}
	if crypto.Keccak256Hash(code).Hex() != account.CodeHash {
		return errors.New("LFJ_STATE_PROOF_CODE")
	}
	return nil
}

func lfjWordAmount(word common.Hash) domain.Amount {
	return domain.Amount(word.Big().String())
}

func lfjRegistryKey(tokenX, tokenY string, step uint32) string {
	first, second := tokenX, tokenY
	if first > second {
		first, second = second, first
	}
	key := crypto.Keccak256Hash(common.HexToHash(first).Bytes(), evmSlotWord(6).Bytes())
	key = crypto.Keccak256Hash(common.HexToHash(second).Bytes(), key[:])
	return crypto.Keccak256Hash(evmSlotWord(uint64(step)).Bytes(), key[:]).Hex()
}

func lfjRegistryMatches(word common.Hash, pool string, step uint32) bool {
	return binary.BigEndian.Uint64(word[:8]) == 0 && word[8] == 0 && word[9] <= 1 &&
		common.BytesToAddress(word[10:30]) == common.HexToAddress(pool) &&
		uint32(binary.BigEndian.Uint16(word[30:])) == step
}

func (batch *accountProofBatch) readLfjProvenBins(pool string, root common.Hash, limit int) ([]domain.LfjBin, error) {
	prefixes, err := appendLfjTreeChildren(nil, 0, root[:], limit)
	if err != nil {
		return nil, err
	}
	batchSize := batch.storageProofBatchSize(lfjNativeProofKeys)
	for _, slot := range []uint64{9, 10} {
		var children []uint32
		for chunk := range slices.Chunk(prefixes, batchSize) {
			keys := make([]string, 0, len(chunk))
			for _, prefix := range chunk {
				keys = append(keys, lfjTreeMappingKey(prefix, slot))
			}
			proof, err := batch.read(pool, keys)
			if err != nil {
				return nil, err
			}
			for i, prefix := range chunk {
				value, err := proof.StorageValue(keys[i])
				if err != nil {
					return nil, err
				}
				bitmap := common.HexToHash(value)
				if bitmap == (common.Hash{}) {
					return nil, errors.New("LFJ_BIN_TREE_EMPTY_CHILD")
				}
				children, err = appendLfjTreeChildren(children, prefix, bitmap[:], limit)
				if err != nil {
					return nil, err
				}
			}
		}
		prefixes = children
	}
	bins := make([]domain.LfjBin, len(prefixes))
	for index, id := range prefixes {
		bins[index].ID = id
	}
	// An odd proof batch size can split a bin's two words across requests.
	// Both words are still proved against the same execution state root.
	binSlots := [...]uint64{7, 1}
	total := len(bins) * len(binSlots)
	for start := 0; start < total; start += batchSize {
		keys := make([]string, min(batchSize, total-start))
		for i := range keys {
			index := start + i
			keys[i] = lfjTreeMappingKey(prefixes[index/len(binSlots)], binSlots[index%len(binSlots)])
		}
		proof, err := batch.read(pool, keys)
		if err != nil {
			return nil, err
		}
		for i, key := range keys {
			value, err := proof.StorageValue(key)
			if err != nil {
				return nil, err
			}
			index := start + i
			bin := &bins[index/len(binSlots)]
			word := common.HexToHash(value)
			if index%len(binSlots) == 0 {
				bin.Reserve0 = lfjWordAmount(common.BytesToHash(word[16:]))
				bin.Reserve1 = lfjWordAmount(common.BytesToHash(word[:16]))
			} else {
				bin.TotalShares = lfjWordAmount(word)
			}
		}
	}
	return bins, nil
}

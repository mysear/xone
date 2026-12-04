package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"strconv"
	"strings"
	"sync"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/provenance"
	"xone/chain-parser-go/internal/rpc"
)

type tridentRPCObservation struct {
	Source   string          `json:"source"`
	Method   string          `json:"method"`
	Params   json.RawMessage `json:"params"`
	Response json.RawMessage `json:"response"`
}

func captureTrident(primary, witness, chainID, tag, blockHash, genesisHash, poolPath, output string) error {
	chain := "evm:" + chainID
	if domain.ValidateChain(chain) != nil || output == "" || primary == witness ||
		!evidenceBlockHash(blockHash) || !evidenceBlockHash(genesisHash) {
		return errors.New("EVIDENCE_TRIDENT_ARGUMENTS")
	}
	height, err := strconv.ParseUint(strings.TrimPrefix(tag, "0x"), 16, 64)
	if err != nil || tag != fmt.Sprintf("0x%x", height) {
		return errors.New("EVIDENCE_TRIDENT_FIXED_HEIGHT_REQUIRED")
	}
	for _, source := range []string{primary, witness} {
		parsed, err := url.Parse(source)
		if err != nil || parsed.Scheme != "https" || parsed.Hostname() == "" || parsed.User != nil || parsed.Fragment != "" {
			return errors.New("EVIDENCE_HTTPS_RPC_REQUIRED")
		}
	}
	pool, err := readTridentPool(poolPath)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 120*time.Second)
	defer cancel()
	var block domain.BlockRef
	var state domain.Pool
	var stateHash string
	var recorderMu sync.Mutex
	observations := []tridentRPCObservation{}
	remaining := provenance.MaxEvidenceBytes / 2
	for index, endpoint := range []string{primary, witness} {
		client := rpc.New([]string{endpoint}, 30*time.Second, 2<<20)
		defer client.HTTP.CloseIdleConnections()
		source := []string{"primary", "witness"}[index]
		client.SetRecorder(func(_ context.Context, _, method string, params json.RawMessage, response []byte) error {
			recorderMu.Lock()
			defer recorderMu.Unlock()
			remaining -= len(params) + len(response) + len(method) + 128
			if remaining < 0 || len(observations) >= 256 {
				return errors.New("EVIDENCE_TRIDENT_CAPTURE_LIMIT")
			}
			observations = append(observations, tridentRPCObservation{
				Source: source, Method: method, Params: bytes.Clone(params), Response: bytes.Clone(response),
			})
			return nil
		})
		var remoteChain string
		if err := client.Call(ctx, "eth_chainId", []any{}, &remoteChain); err != nil {
			return fmt.Errorf("EVIDENCE_TRIDENT_%s_CHAIN: %w", source, err)
		}
		id, err := strconv.ParseUint(strings.TrimPrefix(remoteChain, "0x"), 16, 64)
		if err != nil || remoteChain != fmt.Sprintf("0x%x", id) || strconv.FormatUint(id, 10) != chainID {
			return errors.New("EVIDENCE_TRIDENT_CHAIN_ID")
		}
		adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: chain, Genesis: genesisHash, Pools: []config.PoolConfig{pool}}}
		genesis, err := adapter.Header(ctx, "0x0")
		if err != nil || genesis.Number != 0 || genesis.Hash != genesisHash {
			return errors.New("EVIDENCE_TRIDENT_GENESIS")
		}
		observed, pools, err := adapter.ReadState(ctx, tag, false)
		if err != nil {
			return fmt.Errorf("EVIDENCE_TRIDENT_%s_STATE: %w", source, err)
		}
		if observed.Hash != blockHash || observed.Number != height || len(pools) != 1 {
			return errors.New("EVIDENCE_TRIDENT_BLOCK_MISMATCH")
		}
		digest, err := domain.Hash(pools[0])
		if err != nil {
			return err
		}
		if index == 0 {
			block, state, stateHash = observed, pools[0], digest
		} else if observed != block || digest != stateHash {
			return errors.New("EVIDENCE_TRIDENT_WITNESS_MISMATCH")
		}
	}
	bundle, err := json.MarshalIndent(map[string]any{
		"schema": "trident-pool-state-rpc-observation/v1", "block": block, "genesis_hash": genesisHash,
		"pool_config": pool, "pool": state, "pool_state_sha256": stateHash, "observations": observations,
		"provider_failure_domain_verified": false, "production_ready": false,
	}, "", "  ")
	if err != nil || len(bundle) >= provenance.MaxEvidenceBytes {
		return errors.New("EVIDENCE_TRIDENT_CAPTURE_LIMIT")
	}
	if err := writeNew(output, append(bundle, '\n')); err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(map[string]any{"block": block, "pool_id": state.PoolID, "pool_state_sha256": stateHash})
}

func evidenceBlockHash(value string) bool {
	if len(value) != 66 || !strings.HasPrefix(value, "0x") || value != strings.ToLower(value) {
		return false
	}
	_, err := hex.DecodeString(value[2:])
	return err == nil
}

func readTridentPool(path string) (config.PoolConfig, error) {
	var pool config.PoolConfig
	file, err := os.Open(path)
	if err != nil {
		return pool, errors.New("EVIDENCE_TRIDENT_CONFIG")
	}
	defer file.Close()
	const maxBytes = 64 << 10
	raw, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
	if err != nil || len(raw) > maxBytes {
		return pool, errors.New("EVIDENCE_TRIDENT_CONFIG")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&pool) != nil || decoder.Decode(new(any)) != io.EOF ||
		pool.Protocol != domain.TridentProtocol || pool.TridentConstantProduct == nil || pool.FeeDenominator != domain.TridentFeeDenominator {
		return pool, errors.New("EVIDENCE_TRIDENT_CONFIG")
	}
	return pool, nil
}

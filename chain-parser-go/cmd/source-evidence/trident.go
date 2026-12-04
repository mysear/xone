package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"slices"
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
	Status   int             `json:"status,omitempty"`
}

const tridentEvidenceSchema = "trident-pool-state-rpc-observation/v1"

type tridentEvidence struct {
	Schema                        string                            `json:"schema"`
	Block                         domain.BlockRef                   `json:"block"`
	GenesisHash                   string                            `json:"genesis_hash"`
	PoolConfig                    config.PoolConfig                 `json:"pool_config"`
	Pool                          domain.Pool                       `json:"pool"`
	PoolStateHash                 string                            `json:"pool_state_sha256"`
	ReferenceQuotes               []evm.TridentShareReference       `json:"reference_quotes,omitempty"`
	ReplayRequests                []evm.TridentReplayAccountRequest `json:"replay_requests,omitempty"`
	ReplayAccounts                *evm.TridentReplayAccounts        `json:"replay_accounts,omitempty"`
	Observations                  []tridentRPCObservation           `json:"observations"`
	ProviderFailureDomainVerified bool                              `json:"provider_failure_domain_verified"`
	ProductionReady               bool                              `json:"production_ready"`
}

func captureTrident(primary, witness, chainID, tag, blockHash, genesisHash, poolPath, output string, captureReferences bool, replayAccountsPath string) error {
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
	var replayRequests []evm.TridentReplayAccountRequest
	if replayAccountsPath != "" {
		if err := readTridentInput(replayAccountsPath, &replayRequests); err != nil || len(replayRequests) == 0 || len(replayRequests) > 32 {
			return errors.New("EVIDENCE_TRIDENT_REPLAY_REQUEST")
		}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 120*time.Second)
	defer cancel()
	var block domain.BlockRef
	var state domain.Pool
	var stateHash, stateRoot string
	var references []evm.TridentShareReference
	var replayAccounts *evm.TridentReplayAccounts
	var recorderMu sync.Mutex
	observations := []tridentRPCObservation{}
	remaining := provenance.MaxEvidenceBytes / 2
	for index, endpoint := range []string{primary, witness} {
		client := rpc.New([]string{endpoint}, 30*time.Second, 2<<20)
		defer client.HTTP.CloseIdleConnections()
		source := []string{"primary", "witness"}[index]
		client.SetHTTPRecorder(func(_ context.Context, _, method string, params json.RawMessage, response []byte, status int) error {
			recorderMu.Lock()
			defer recorderMu.Unlock()
			remaining -= len(params) + len(response) + len(method) + 128
			if remaining < 0 || len(observations) >= 256 {
				return errors.New("EVIDENCE_TRIDENT_CAPTURE_LIMIT")
			}
			observations = append(observations, tridentRPCObservation{
				Source: source, Method: method, Params: bytes.Clone(params), Response: bytes.Clone(response), Status: status,
			})
			return nil
		})
		observed, poolState, digest, root, err := readTridentSource(ctx, client, chainID, tag, blockHash, genesisHash, height, pool)
		if err != nil {
			return fmt.Errorf("EVIDENCE_TRIDENT_%s_STATE: %w", source, err)
		}
		if index == 0 {
			block, state, stateHash, stateRoot = observed, poolState, digest, root
		} else if observed != block || digest != stateHash || root != stateRoot {
			return errors.New("EVIDENCE_TRIDENT_WITNESS_MISMATCH")
		}
		if captureReferences {
			adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: chain}}
			rows, err := adapter.ReadTridentShareReferences(ctx, observed, poolState)
			if err != nil {
				return fmt.Errorf("EVIDENCE_TRIDENT_%s_REFERENCE: %w", source, err)
			}
			if index == 0 {
				references = rows
			} else if !slices.Equal(references, rows) {
				return errors.New("EVIDENCE_TRIDENT_REFERENCE_WITNESS_MISMATCH")
			}
		}
		if len(replayRequests) != 0 {
			adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: chain}}
			image, err := adapter.ReadTridentReplayAccounts(ctx, observed, replayRequests)
			if err != nil {
				return fmt.Errorf("EVIDENCE_TRIDENT_%s_REPLAY_ACCOUNTS: %w", source, err)
			}
			if image.StateRoot != root {
				return errors.New("EVIDENCE_TRIDENT_ACCOUNT_ROOT_MISMATCH")
			}
			if index == 0 {
				replayAccounts = &image
			} else if !sameTridentReplayAccounts(replayAccounts, &image) {
				return errors.New("EVIDENCE_TRIDENT_REPLAY_ACCOUNT_WITNESS_MISMATCH")
			}
		}
	}
	bundle, err := json.MarshalIndent(tridentEvidence{
		Schema: tridentEvidenceSchema, Block: block, GenesisHash: genesisHash, PoolConfig: pool,
		Pool: state, PoolStateHash: stateHash, ReferenceQuotes: references, Observations: observations,
		ReplayRequests: replayRequests, ReplayAccounts: replayAccounts,
	}, "", "  ")
	if err != nil || len(bundle) >= provenance.MaxEvidenceBytes {
		return errors.New("EVIDENCE_TRIDENT_CAPTURE_LIMIT")
	}
	if err := writeNew(output, append(bundle, '\n')); err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(map[string]any{"block": block, "state_root": stateRoot, "pool_id": state.PoolID, "pool_state_sha256": stateHash, "reference_quotes": len(references)})
}

func readTridentSource(ctx context.Context, client *rpc.Client, chainID, tag, blockHash, genesisHash string, height uint64, pool config.PoolConfig) (domain.BlockRef, domain.Pool, string, string, error) {
	chain := "evm:" + chainID
	var remoteChain string
	if err := client.Call(ctx, "eth_chainId", []any{}, &remoteChain); err != nil {
		return domain.BlockRef{}, domain.Pool{}, "", "", err
	}
	id, err := strconv.ParseUint(strings.TrimPrefix(remoteChain, "0x"), 16, 64)
	if err != nil || remoteChain != fmt.Sprintf("0x%x", id) || strconv.FormatUint(id, 10) != chainID {
		return domain.BlockRef{}, domain.Pool{}, "", "", errors.New("EVIDENCE_TRIDENT_CHAIN_ID")
	}
	adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: chain, Genesis: genesisHash, Pools: []config.PoolConfig{pool}}}
	genesis, err := adapter.Header(ctx, "0x0")
	if err != nil || genesis.Number != 0 || genesis.Hash != genesisHash {
		return domain.BlockRef{}, domain.Pool{}, "", "", errors.New("EVIDENCE_TRIDENT_GENESIS")
	}
	observed, pools, root, err := adapter.ReadStateWithRoot(ctx, tag)
	if err != nil {
		return domain.BlockRef{}, domain.Pool{}, "", "", err
	}
	if observed.Hash != blockHash || observed.Number != height || len(pools) != 1 || !evidenceBlockHash(root) {
		return domain.BlockRef{}, domain.Pool{}, "", "", errors.New("EVIDENCE_TRIDENT_BLOCK_MISMATCH")
	}
	digest, err := domain.Hash(pools[0])
	if err != nil {
		return domain.BlockRef{}, domain.Pool{}, "", "", err
	}
	return observed, pools[0], digest, root, nil
}

type tridentReplayTransport struct {
	mu           sync.Mutex
	observations []tridentRPCObservation
	next         int
}

func (t *tridentReplayTransport) RoundTrip(req *http.Request) (*http.Response, error) {
	if req.Body != nil {
		defer req.Body.Close()
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	if err := req.Context().Err(); err != nil {
		return nil, err
	}
	if t.next >= len(t.observations) || req.Method != http.MethodPost || req.Body == nil {
		return nil, errors.New("EVIDENCE_TRIDENT_UNEXPECTED_RPC")
	}
	var request struct {
		Method string          `json:"method"`
		Params json.RawMessage `json:"params"`
	}
	if err := json.NewDecoder(io.LimitReader(req.Body, 1<<20)).Decode(&request); err != nil {
		return nil, errors.New("EVIDENCE_TRIDENT_REPLAY_REQUEST")
	}
	observation := t.observations[t.next]
	var observedParams, requestedParams bytes.Buffer
	if observation.Method != request.Method ||
		json.Compact(&observedParams, observation.Params) != nil ||
		json.Compact(&requestedParams, request.Params) != nil ||
		!bytes.Equal(observedParams.Bytes(), requestedParams.Bytes()) {
		return nil, errors.New("EVIDENCE_TRIDENT_REPLAY_SEQUENCE")
	}
	t.next++
	status := observation.Status
	if status == 0 {
		status = http.StatusOK
	}
	// Re-compact the stored JSON so the capture file's indentation does not
	// consume the RPC response budget used during the original read.
	var response bytes.Buffer
	if json.Compact(&response, observation.Response) != nil {
		return nil, errors.New("EVIDENCE_TRIDENT_REPLAY_RESPONSE")
	}
	return &http.Response{
		StatusCode: status, Body: io.NopCloser(bytes.NewReader(response.Bytes())),
		Header:  http.Header{"Content-Type": []string{"application/json"}},
		Request: req, ContentLength: int64(response.Len()),
	}, nil
}

func verifyTrident(data []byte, templatePath, fixtureOut string) error {
	var evidence tridentEvidence
	decoder := json.NewDecoder(bytes.NewReader(data))
	decoder.DisallowUnknownFields()
	if decoder.Decode(&evidence) != nil || decoder.Decode(new(any)) != io.EOF ||
		evidence.Schema != tridentEvidenceSchema || evidence.ProviderFailureDomainVerified || evidence.ProductionReady ||
		len(evidence.Observations) == 0 || len(evidence.Observations) > 256 ||
		len(evidence.ReferenceQuotes) > 4 ||
		len(evidence.ReplayRequests) > 32 || (len(evidence.ReplayRequests) == 0) != (evidence.ReplayAccounts == nil) ||
		!evidenceBlockHash(evidence.Block.Hash) || !evidenceBlockHash(evidence.GenesisHash) ||
		!strings.HasPrefix(evidence.Block.ChainKey, "evm:") || domain.ValidateChain(evidence.Block.ChainKey) != nil ||
		!validTridentEvidencePool(evidence.PoolConfig) {
		return errors.New("EVIDENCE_TRIDENT_FORMAT")
	}
	expected, err := domain.Hash(evidence.Pool)
	if err != nil || expected != evidence.PoolStateHash {
		return errors.New("EVIDENCE_TRIDENT_STATE_HASH")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	const replayURL = "https://trident-evidence.invalid"
	transports := map[string]*tridentReplayTransport{"primary": {}, "witness": {}}
	for _, item := range evidence.Observations {
		transport := transports[item.Source]
		if transport == nil || len(item.Response) > 4<<20 || (item.Status != 0 && (item.Status < 100 || item.Status > 599)) {
			return errors.New("EVIDENCE_TRIDENT_FORMAT")
		}
		transport.observations = append(transport.observations, item)
	}
	var stateRoot string
	for _, source := range []string{"primary", "witness"} {
		transport := transports[source]
		client := rpc.New([]string{replayURL}, 15*time.Second, 2<<20)
		client.HTTP.Transport = transport
		observed, poolState, digest, root, err := readTridentSource(
			ctx, client, strings.TrimPrefix(evidence.Block.ChainKey, "evm:"),
			fmt.Sprintf("0x%x", evidence.Block.Number), evidence.Block.Hash, evidence.GenesisHash,
			evidence.Block.Number, evidence.PoolConfig,
		)
		if err != nil {
			return fmt.Errorf("EVIDENCE_TRIDENT_%s_REPLAY: %w", source, err)
		}
		if stateRoot != "" && root != stateRoot {
			return errors.New("EVIDENCE_TRIDENT_WITNESS_STATE_ROOT_MISMATCH")
		}
		stateRoot = root
		if len(evidence.ReferenceQuotes) > 0 {
			adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: observed.ChainKey}}
			rows, err := adapter.ReadTridentShareReferences(ctx, observed, poolState)
			if err != nil {
				return fmt.Errorf("EVIDENCE_TRIDENT_%s_REFERENCE_REPLAY: %w", source, err)
			}
			if !slices.Equal(evidence.ReferenceQuotes, rows) {
				return errors.New("EVIDENCE_TRIDENT_REFERENCE_REPLAY_MISMATCH")
			}
		}
		if evidence.ReplayAccounts != nil {
			adapter := evm.Adapter{Client: client, Chain: config.Chain{Key: observed.ChainKey}}
			image, err := adapter.ReadTridentReplayAccounts(ctx, observed, evidence.ReplayRequests)
			if err != nil {
				return fmt.Errorf("EVIDENCE_TRIDENT_%s_ACCOUNT_REPLAY: %w", source, err)
			}
			if image.StateRoot != root || !sameTridentReplayAccounts(evidence.ReplayAccounts, &image) {
				return errors.New("EVIDENCE_TRIDENT_ACCOUNT_REPLAY_MISMATCH")
			}
		}
		if transport.next != len(transport.observations) || observed != evidence.Block || digest != expected {
			return errors.New("EVIDENCE_TRIDENT_REPLAY_MISMATCH")
		}
	}
	if templatePath != "" {
		if err := exportTridentFixture(evidence, templatePath, fixtureOut); err != nil {
			return err
		}
	}
	return json.NewEncoder(os.Stdout).Encode(map[string]any{
		"block": evidence.Block, "pool_id": evidence.Pool.PoolID, "pool_state_sha256": expected,
		"state_root": stateRoot,
		"observations_replayed": len(evidence.Observations), "production_ready": false,
		"reference_quotes": len(evidence.ReferenceQuotes),
	})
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
	if err := readTridentInput(path, &pool); err != nil || !validTridentEvidencePool(pool) {
		return pool, errors.New("EVIDENCE_TRIDENT_CONFIG")
	}
	return pool, nil
}

func readTridentInput(path string, out any) error {
	file, err := os.Open(path)
	if err != nil {
		return err
	}
	defer file.Close()
	const maxBytes = 64 << 10
	raw, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
	if err != nil || len(raw) > maxBytes {
		return errors.New("EVIDENCE_TRIDENT_INPUT_LIMIT")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if decoder.Decode(out) != nil || decoder.Decode(new(any)) != io.EOF {
		return errors.New("EVIDENCE_TRIDENT_INPUT")
	}
	return nil
}

func sameTridentReplayAccounts(a, b *evm.TridentReplayAccounts) bool {
	left, leftErr := domain.Hash(a)
	right, rightErr := domain.Hash(b)
	return leftErr == nil && rightErr == nil && left == right
}

func validTridentEvidencePool(pool config.PoolConfig) bool {
	return pool.Protocol == domain.TridentProtocol && pool.TridentConstantProduct != nil &&
		pool.FeeDenominator == domain.TridentFeeDenominator
}

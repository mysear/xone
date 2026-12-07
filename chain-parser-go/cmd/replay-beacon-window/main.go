// replay-beacon-window runs the normal EVM decoder against recorded-response
// servers. It supports a signed Ethereum head or an explicitly numbered window
// whose provider finality observations are checked by the caller.
package main

import (
	"context"
	"crypto/sha256"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net/url"
	"os"
	"strconv"
	"time"

	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/provenance"
	"xone/chain-parser-go/internal/rpc"
)

type observation struct {
	Block  domain.BlockRef `json:"block"`
	Digest string          `json:"staged_sha256"`
}

type windowReport struct {
	SignedHeight uint64        `json:"signed_height"`
	SignedHash   string        `json:"signed_hash"`
	Rows         []observation `json:"rows"`
}

func checkReplayEndpoints(chain config.Chain) error {
	urls := append([]string(nil), chain.RPCURLs...)
	if chain.ProofRPCURL != "" {
		urls = append(urls, chain.ProofRPCURL)
	}
	for _, raw := range urls {
		u, err := url.Parse(raw)
		if err != nil || u.Scheme != "http" || u.Hostname() != "127.0.0.1" ||
			u.User != nil || u.Path != "" || u.ForceQuery || u.RawQuery != "" || u.Fragment != "" {
			return errors.New("REPLAY_LOOPBACK_REQUIRED")
		}
		port, err := strconv.Atoi(u.Port())
		if err != nil || port < 1 || port > 65535 || raw != "http://127.0.0.1:"+strconv.Itoa(port) {
			return errors.New("REPLAY_LOOPBACK_REQUIRED")
		}
	}
	return nil
}

func stagedDigest(pools []domain.Pool, facts domain.FactBlock) (string, error) {
	raw, err := json.Marshal(ingest.StagedPoolState{
		Block: facts.Block, Pools: pools, Swaps: facts.Swaps, Liquidity: facts.Liquidity,
	})
	if err != nil {
		return "", err
	}
	return fmt.Sprintf("%x", sha256.Sum256(raw)), nil
}

func replay(ctx context.Context, cfg *config.Snapshot, base, last uint64) (*windowReport, error) {
	if len(cfg.Config.Chains) != 1 {
		return nil, errors.New("REPLAY_MAINNET_PROFILE")
	}
	chain := cfg.Config.Chains[0]
	policy := chain.BeaconFinality
	if chain.Key != "evm:1" || policy == nil || len(chain.RPCURLs) != 2 || chain.RPCURLs[0] == chain.RPCURLs[1] {
		return nil, errors.New("REPLAY_MAINNET_PROFILE")
	}
	if err := checkReplayEndpoints(chain); err != nil {
		return nil, err
	}
	proof, err := provenance.ReadOnlineBeaconProof(cfg.Resolve(policy.ProofFile), policy.CheckpointRoot)
	if err != nil {
		return nil, err
	}
	height, hash := proof.ExecutionBlock()
	if base == 0 || base > last || last > height || height-base > 128 || height-base > cfg.Config.Startup.MaxTail {
		return nil, errors.New("REPLAY_WINDOW")
	}
	client := rpc.New(chain.RPCURLs, time.Duration(cfg.Config.Journal.TimeoutMS)*time.Millisecond, cfg.Config.Journal.MaxBytes)
	defer client.HTTP.CloseIdleConnections()
	adapter := &evm.Adapter{Chain: chain, Client: client}
	reader := evm.BeaconAncestorReader{Adapter: adapter}
	// The owner reads the signed tip with the native body path and the intervening ancestors as headers.
	expected := map[uint64]string{height: hash}
	for h := height; h > base; h-- {
		var ref domain.BlockRef
		tag := fmt.Sprintf("0x%x", h)
		if h == height {
			ref, err = adapter.Header(ctx, tag)
		} else {
			ref, err = reader.Header(ctx, tag)
		}
		if err != nil {
			return nil, fmt.Errorf("ancestor %d: %w", h, err)
		}
		if ref.Number != h || ref.Hash != expected[h] {
			return nil, errors.New("REPLAY_ANCESTRY")
		}
		expected[h-1] = ref.ParentHash
	}
	var rows []observation
	var previous []domain.Pool
	for h := base; ; h++ {
		block, pools, facts, err := adapter.ReadCompleteFacts(ctx, fmt.Sprintf("0x%x", h))
		if err != nil {
			return nil, fmt.Errorf("decode %d: %w", h, err)
		}
		if block.Number != h || block.Hash != expected[h] {
			return nil, errors.New("REPLAY_BLOCK")
		}
		if err := evm.VerifyNativePoolTransitions(chain, previous, pools, []domain.FactBlock{facts}); err != nil {
			return nil, fmt.Errorf("decode %d: %w", h, err)
		}
		digest, err := stagedDigest(pools, facts)
		if err != nil {
			return nil, err
		}
		rows = append(rows, observation{block, digest})
		previous = pools
		if h == last {
			break
		}
	}
	return &windowReport{SignedHeight: height, SignedHash: hash, Rows: rows}, nil
}
func run() error {
	path := flag.String("config", "", "local replay config")
	base := flag.Uint64("first", 0, "first height")
	last := flag.Uint64("last", 0, "last height")
	providerFinalized := flag.Bool("provider-finalized", false, "decode a numbered window from a provider-finalized capture on loopback")
	ancestry := flag.String("verify-finalized-ancestry", "", "verify an NDJSON header path between the two block references supplied on stdin")
	lmProofs := flag.String("verify-bsc-lm-migration", "", "verify the retained BSC LM migration headers and account proofs")
	parliaHeaders := flag.String("parlia-headers", "", "require a signed BSC Fermi-era NDJSON window during a provider-finalized replay")
	parliaAnchor := flag.String("parlia-anchor", "", "independently pinned epoch hash for --parlia-headers")
	flag.Parse()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute)
	defer cancel()
	if *lmProofs != "" {
		if *path != "" || *base != 0 || *last != 0 || *providerFinalized || *ancestry != "" ||
			*parliaHeaders != "" || *parliaAnchor != "" {
			return errors.New("REPLAY_BSC_LM_MIGRATION_ARGUMENTS")
		}
		return replayBscLmMigration(ctx, *lmProofs)
	}
	if (*parliaHeaders == "") != (*parliaAnchor == "") || (*parliaHeaders != "" && (!*providerFinalized || *ancestry != "")) {
		return errors.New("REPLAY_PARLIA_ARGUMENTS")
	}
	if *ancestry != "" {
		var bounds finalizedAncestryBounds
		decoder := json.NewDecoder(io.LimitReader(os.Stdin, 4097))
		decoder.DisallowUnknownFields()
		if err := decoder.Decode(&bounds); err != nil {
			return err
		}
		if err := decoder.Decode(new(any)); err != io.EOF {
			return errors.New("FINALIZED_ANCESTRY_BOUNDS")
		}
		report, err := verifyFinalizedAncestry(ctx, *ancestry, bounds)
		if err != nil {
			return err
		}
		return json.NewEncoder(os.Stdout).Encode(report)
	}
	cfg, err := config.Load(*path, "chain-parser-go")
	if err != nil {
		return err
	}
	if *providerFinalized {
		parlia, err := parliaReplayWindow(ctx, cfg, *base, *last, *parliaHeaders, *parliaAnchor)
		if err != nil {
			return err
		}
		window, err := replayProviderWindow(ctx, cfg, *base, *last, parlia)
		if err != nil {
			return err
		}
		return json.NewEncoder(os.Stdout).Encode(window)
	}
	rows, err := replay(ctx, cfg, *base, *last)
	if err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(rows)
}

func parliaReplayWindow(ctx context.Context, cfg *config.Snapshot, first, last uint64, path, anchor string) (*evm.ParliaWindow, error) {
	if path == "" {
		return nil, nil
	}
	if len(cfg.Config.Chains) != 1 || cfg.Config.Chains[0].Key != "evm:56" {
		return nil, errors.New("REPLAY_PARLIA_BSC_REQUIRED")
	}
	var hash common.Hash
	if err := hash.UnmarshalText([]byte(anchor)); err != nil {
		return nil, err
	}
	file, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	window, err := evm.VerifyParliaWindow(ctx, file, hash)
	if err != nil {
		return nil, err
	}
	if first < window.Anchor.Height || last > window.Finalized.Height {
		return nil, errors.New("REPLAY_PARLIA_FINALIZED_COVERAGE")
	}
	return &window, nil
}
func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

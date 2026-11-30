// verify-parlia-window verifies BSC headers using an operator-pinned epoch hash.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"
	"syscall"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/chain/evm"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := run(ctx); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run(ctx context.Context) error {
	anchor := flag.String("anchor", "", "independently pinned BSC mainnet epoch block hash")
	input := flag.String("headers", "", "contiguous Fermi-era NDJSON RPC headers starting at the anchor")
	anchorHeight := flag.Uint64("anchor-height", 0, "pinned epoch height for RPC refresh")
	endpoint := flag.String("refresh-rpc", "", "HTTPS BSC execution RPC for refreshing the signed window")
	interval := flag.Duration("refresh-interval", 0, "repeat RPC refresh at this interval (zero runs once)")
	previousInput := flag.String("previous-headers", "", "previous signed window to verify a trust anchor rotation")
	previousAnchor := flag.String("previous-anchor", "", "pinned epoch hash of the previous signed window")
	flag.Parse()
	if *input == "" || flag.NArg() != 0 || (*previousInput == "") != (*previousAnchor == "") {
		return errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	hash, err := parseAnchor(*anchor)
	if err != nil {
		return err
	}
	if *endpoint != "" {
		if *previousInput != "" {
			return errors.New("PARLIA_WINDOW_ARGUMENTS")
		}
		return refreshProof(ctx, *input, *endpoint, *anchorHeight, hash, *interval)
	}
	if *anchorHeight != 0 || *interval != 0 {
		return errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	verified, err := verifyWindowFile(ctx, *input, hash)
	if err != nil {
		return err
	}
	if *previousInput != "" {
		previousHash, err := parseAnchor(*previousAnchor)
		if err != nil {
			return err
		}
		previous, err := verifyWindowFile(ctx, *previousInput, previousHash)
		if err != nil {
			return fmt.Errorf("previous anchor window: %w", err)
		}
		if err := evm.ValidateParliaAnchorRotation(previous, verified); err != nil {
			return err
		}
	}
	return json.NewEncoder(os.Stdout).Encode(verified)
}

func parseAnchor(anchor string) (common.Hash, error) {
	var hash common.Hash
	if len(anchor) != 2+2*common.HashLength || anchor[:2] != "0x" {
		return hash, errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	err := hash.UnmarshalText([]byte(anchor))
	return hash, err
}

func verifyWindowFile(ctx context.Context, path string, hash common.Hash) (evm.ParliaWindow, error) {
	file, err := os.Open(path)
	if err != nil {
		return evm.ParliaWindow{}, err
	}
	defer file.Close()
	return evm.VerifyParliaWindow(ctx, file, hash)
}

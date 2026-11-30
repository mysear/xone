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
	flag.Parse()
	if *input == "" || len(*anchor) != 2+2*common.HashLength || (*anchor)[:2] != "0x" || flag.NArg() != 0 {
		return errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	var hash common.Hash
	if err := hash.UnmarshalText([]byte(*anchor)); err != nil {
		return err
	}
	if *endpoint != "" {
		return refreshProof(ctx, *input, *endpoint, *anchorHeight, hash, *interval)
	}
	if *anchorHeight != 0 || *interval != 0 {
		return errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	file, err := os.Open(*input)
	if err != nil {
		return err
	}
	defer file.Close()
	verified, err := evm.VerifyParliaWindow(ctx, file, hash)
	if err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(verified)
}

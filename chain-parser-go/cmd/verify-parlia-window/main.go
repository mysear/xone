// verify-parlia-window verifies offline BSC header attestations using an
// operator-pinned epoch header hash as the trust anchor.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"os/signal"

	"github.com/ethereum/go-ethereum/common"
	"xone/chain-parser-go/internal/chain/evm"
)

func main() {
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt)
	defer stop()
	if err := run(ctx); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func run(ctx context.Context) error {
	anchor := flag.String("anchor", "", "independently pinned BSC mainnet epoch block hash")
	input := flag.String("headers", "", "contiguous Fermi-era NDJSON RPC headers starting at the anchor")
	flag.Parse()
	if *input == "" || len(*anchor) != 2+2*common.HashLength || (*anchor)[:2] != "0x" || flag.NArg() != 0 {
		return errors.New("PARLIA_WINDOW_ARGUMENTS")
	}
	var hash common.Hash
	if err := hash.UnmarshalText([]byte(*anchor)); err != nil {
		return err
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

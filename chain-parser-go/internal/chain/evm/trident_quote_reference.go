package evm

import (
	"context"
	"errors"
	"fmt"
	"math/big"
	"strings"

	"xone/chain-parser-go/internal/domain"
)

// TridentShareReference records native share math and vault conversions as
// separate observations at the same block.
type TridentShareReference struct {
	TokenIn             string        `json:"token_in"`
	TokenOut            string        `json:"token_out"`
	ExactInShares       domain.Amount `json:"exact_in_shares"`
	ExactInOutputShares domain.Amount `json:"exact_in_output_shares"`
	ExactInInputAtoms   domain.Amount `json:"exact_in_input_atoms_rounded_up"`
	ExactInOutputAtoms  domain.Amount `json:"exact_in_output_atoms_rounded_down"`
	ExactOutShares      domain.Amount `json:"exact_out_shares"`
	NativeInputShares   domain.Amount `json:"native_input_shares"`
	NativeInputAtoms    domain.Amount `json:"native_input_atoms_rounded_up"`
	ExactOutAtoms       domain.Amount `json:"exact_out_atoms_rounded_down"`
}

func (a *Adapter) ReadTridentShareReferences(ctx context.Context, block domain.BlockRef, pool domain.Pool) ([]TridentShareReference, error) {
	state := pool.TridentConstantProduct
	if state == nil || pool.Protocol != domain.TridentProtocol || pool.ChainKey != a.Chain.Key ||
		block.ChainKey != pool.ChainKey || state.BlockHash != block.Hash || state.TimestampMS != block.TimestampMS {
		return nil, errors.New("TRIDENT_REFERENCE_BINDING")
	}
	if err := pool.Validate(); err != nil {
		return nil, err
	}
	anchor := map[string]any{"blockHash": block.Hash, "requireCanonical": true}
	scalar := func(address, signature, args string) (domain.Amount, error) {
		raw, err := a.stableCall(ctx, address, singletonSelector(signature)+args, anchor, 1)
		if err != nil {
			return "", err
		}
		return domain.AmountFromBytes(raw)
	}
	addressWord := func(address string) string { return strings.Repeat("0", 24) + address[2:] }
	// Both pool getters take bytes containing one token address and one uint256.
	poolQuote := func(signature, token string, shares *big.Int) (domain.Amount, error) {
		args := fmt.Sprintf("%064x%064x%s%064x", 32, 64, addressWord(token), shares)
		return scalar(pool.PoolID, signature, args)
	}
	toAmount := func(token string, shares domain.Amount, roundUp uint8) (domain.Amount, error) {
		args := fmt.Sprintf("%s%064x%064x", addressWord(token), shares.Big(), roundUp)
		return scalar(state.BentoBox.Address, "toAmount(address,uint256,bool)", args)
	}
	tokens := [2]string{pool.Token0, pool.Token1}
	rows := make([]TridentShareReference, 0, 4)
	for from, tokenIn := range tokens {
		to := 1 - from
		tokenOut := tokens[to]
		for _, divisor := range []int64{10_000, 100} {
			input := new(big.Int).Div(state.Tokens[from].ReserveShares.Big(), big.NewInt(divisor))
			target := new(big.Int).Div(state.Tokens[to].ReserveShares.Big(), big.NewInt(divisor))
			if target.Sign() == 0 || input.Sign() == 0 {
				continue
			}
			outputShares, err := poolQuote("getAmountOut(bytes)", tokenIn, input)
			if err != nil {
				return nil, err
			}
			inputShares, err := poolQuote("getAmountIn(bytes)", tokenOut, target)
			if err != nil {
				return nil, err
			}
			row := TridentShareReference{
				TokenIn: tokenIn, TokenOut: tokenOut, ExactInShares: domain.Amount(input.String()),
				ExactInOutputShares: outputShares, ExactOutShares: domain.Amount(target.String()), NativeInputShares: inputShares,
			}
			for _, conversion := range []struct {
				token   string
				shares  domain.Amount
				roundUp uint8
				dest    *domain.Amount
			}{
				{tokenIn, row.ExactInShares, 1, &row.ExactInInputAtoms},
				{tokenOut, outputShares, 0, &row.ExactInOutputAtoms},
				{tokenIn, inputShares, 1, &row.NativeInputAtoms},
				{tokenOut, row.ExactOutShares, 0, &row.ExactOutAtoms},
			} {
				*conversion.dest, err = toAmount(conversion.token, conversion.shares, conversion.roundUp)
				if err != nil {
					return nil, err
				}
			}
			rows = append(rows, row)
		}
	}
	if len(rows) == 0 {
		return nil, errors.New("TRIDENT_REFERENCE_NO_AMOUNTS")
	}
	if err := a.ConfirmBlock(ctx, block); err != nil {
		return nil, err
	}
	return rows, nil
}

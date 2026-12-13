// Offline oracle. The caller pins both public archives and the entire op-geth source.
package main

import (
	"encoding/json"
	"math/big"
	"os"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/common/hexutil"
	"github.com/ethereum/go-ethereum/core/types"
)

type observation struct {
	Chain   uint64
	BaseFee *hexutil.Big
	Deposit hexutil.Bytes
	Rows    []struct {
		Tx   *types.Transaction
		Hash common.Hash
		From common.Address
		Gas  uint64
	}
}

type fee struct {
	L1, L1GasUsed, Price *hexutil.Big
	Total                string
}

func check(ok bool) {
	if !ok {
		panic("historical fee evidence mismatch")
	}
}

func replay(block observation) []fee {
	// Jovian L1 attributes. No receipt fee fields are supplied to this runner.
	d := block.Deposit
	check(len(d) == 178 && hexutil.Encode(d[:4]) == "0x3db6be2b")
	number := func(b []byte) *big.Int { return new(big.Int).SetBytes(b) }
	check(number(d[164:176]).Sign() == 0)
	fjord := types.NewL1CostFuncFjord(number(d[36:68]), number(d[68:100]), number(d[4:8]), number(d[8:12]))
	chain := new(big.Int).SetUint64(block.Chain)
	signer := types.LatestSignerForChainID(chain)
	base := block.BaseFee.ToInt()
	out := make([]fee, 0, len(block.Rows))
	for _, row := range block.Rows {
		tx := row.Tx
		check(tx.Type() == types.DynamicFeeTxType && tx.ChainId().Cmp(chain) == 0 && tx.Hash() == row.Hash)
		from, err := types.Sender(signer, tx)
		check(err == nil && from == row.From && row.Gas > 0 && row.Gas <= tx.Gas())
		tip, err := tx.EffectiveGasTip(base)
		check(err == nil && tx.GasTipCap().Cmp(tx.GasFeeCap()) <= 0)
		price := new(big.Int).Add(tip, base)
		l1, gas := fjord(tx.RollupCostData())
		total := new(big.Int).Mul(price, new(big.Int).SetUint64(row.Gas))
		total.Add(total, l1)
		out = append(out, fee{(*hexutil.Big)(l1), (*hexutil.Big)(gas), (*hexutil.Big)(price), total.String()})
	}
	return out
}

func main() {
	var inputs []observation
	check(json.NewDecoder(os.Stdin).Decode(&inputs) == nil)
	var output [][]fee
	for _, block := range inputs {
		output = append(output, replay(block))
	}
	check(json.NewEncoder(os.Stdout).Encode(output) == nil)
}

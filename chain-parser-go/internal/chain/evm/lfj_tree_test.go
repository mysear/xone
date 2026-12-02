package evm

import (
	"context"
	"encoding/json"
	"fmt"
	"math/big"
	"net/http"
	"net/http/httptest"
	"reflect"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/ethereum/go-ethereum/accounts/abi"
	"github.com/ethereum/go-ethereum/common"

	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/rpc"
)

func TestLfjIndexedBinsBatchSparseStateAndRejectIncompleteIndexes(t *testing.T) {
	const height = 98608164
	pool := common.HexToAddress("0x" + strings.Repeat("ab", 20))
	address, _ := v3MulticallDeployment("evm:43114")
	anchor := map[string]any{"blockHash": "0x" + strings.Repeat("12", 32), "requireCanonical": true}
	multicall, err := abi.JSON(strings.NewReader(`[{"type":"function","name":"aggregate","inputs":[{"name":"calls","type":"tuple[]","components":[{"name":"target","type":"address"},{"name":"callData","type":"bytes"}]}],"outputs":[{"type":"uint256"},{"type":"bytes[]"}]}]`))
	if err != nil {
		t.Fatal(err)
	}
	method := multicall.Methods["aggregate"]
	type view struct {
		Target   common.Address
		CallData []byte
	}
	var ids []uint32
	for id := uint32(0x7ffff0); id <= 0x7fffff; id++ {
		ids = append(ids, id)
	}
	ids = append(ids, 0x800005)
	mask := func(from, through uint32) *big.Int {
		word := new(big.Int)
		for bit := from; bit <= through; bit++ {
			word.SetBit(word, int(bit), 1)
		}
		return word
	}
	const branch127 = "0x5c485308c4938a6e593e0283b5c4faa131f45e2e27b69a94168c41405cb26b25"
	if key := lfjTreeMappingKey(127, 9); key != branch127 {
		t.Fatalf("incorrect Solidity mapping slot: %s", key)
	}
	for _, tc := range []struct {
		name, wantError string
		limit           int
	}{
		{"all bins", "", 17},
		{"limit", "LFJ_TREE_BUDGET_OR_ORDER", 16},
		{"empty child", "LFJ_BIN_TREE_EMPTY_CHILD", 17},
		{"missing bin", "LFJ_TREE_REVERSE_LINK", 17},
		{"wrong execution height", "LFJ_BIN_MULTICALL_ANCHOR", 17},
		{"zero supply", "LFJ_BIN_SET", 17},
	} {
		t.Run(tc.name, func(t *testing.T) {
			firstLeaf := mask(240, 255)
			if tc.name == "missing bin" {
				firstLeaf.SetBit(firstLeaf, 246, 0)
			}
			if tc.name == "empty child" {
				firstLeaf.SetUint64(0)
			}
			words := map[string]*big.Int{
				"0x8": mask(127, 128), branch127: mask(255, 255),
				lfjTreeMappingKey(128, 9): mask(0, 0), lfjTreeMappingKey(0x7fff, 10): firstLeaf,
				lfjTreeMappingKey(0x8000, 10): mask(5, 5),
			}
			var storageReads, aggregates atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
				var call struct {
					ID     json.RawMessage
					Method string
					Params []json.RawMessage
				}
				if err := json.NewDecoder(req.Body).Decode(&call); err != nil || len(call.Params) < 2 {
					t.Errorf("invalid RPC: %v", err)
					return
				}
				var pinned map[string]any
				if err := json.Unmarshal(call.Params[len(call.Params)-1], &pinned); err != nil || !reflect.DeepEqual(pinned, anchor) {
					t.Errorf("unbound RPC: %s", call.Method)
					return
				}
				var result string
				switch call.Method {
				case "eth_getStorageAt":
					storageReads.Add(1)
					var target, slot string
					json.Unmarshal(call.Params[0], &target)
					json.Unmarshal(call.Params[1], &slot)
					if target != strings.ToLower(pool.Hex()) || words[slot] == nil {
						t.Errorf("unexpected storage slot: %s %s", target, slot)
						return
					}
					result = fmt.Sprintf("0x%064x", words[slot])
				case "eth_call":
					aggregates.Add(1)
					var target struct{ To, Data string }
					json.Unmarshal(call.Params[0], &target)
					data := common.FromHex(target.Data)
					if target.To != address || len(data) < 4 || !slices.Equal(data[:4], method.ID) {
						t.Errorf("wrong multicall target or selector: %s", target.To)
						return
					}
					args, err := method.Inputs.Unpack(data[4:])
					if err != nil {
						t.Error(err)
						return
					}
					views := *abi.ConvertType(args[0], new([]view)).(*[]view)
					values := make([][]byte, len(views))
					for i, entry := range views {
						d := entry.CallData
						id := uint32(new(big.Int).SetBytes(d[len(d)-32:]).Uint64())
						if entry.Target != pool {
							t.Errorf("unexpected getter receiver: %s", entry.Target)
							return
						}
						switch fmt.Sprintf("0x%x", d[:4]) {
						case singletonSelector("getNextNonEmptyBin(bool,uint24)"):
							link := uint32(lfjTreeLastID)
							index, _ := slices.BinarySearch(ids, id)
							if id == 0 {
								link = ids[0]
							} else if index > 0 {
								link = ids[index-1]
							}
							values[i] = common.LeftPadBytes(new(big.Int).SetUint64(uint64(link)).Bytes(), 32)
						case singletonSelector("getBin(uint24)"):
							values[i] = common.FromHex(fmt.Sprintf("0x%064x%064x", id, 2))
						case singletonSelector("totalSupply(uint256)"):
							values[i] = common.FromHex(fmt.Sprintf("0x%064x", 3))
							if tc.name == "zero supply" && id == ids[0] {
								values[i][31] = 0
							}
						default:
							t.Errorf("unexpected getter for %d", id)
							return
						}
					}
					at := int64(height)
					if tc.name == "wrong execution height" {
						at++
					}
					data, err = method.Outputs.Pack(big.NewInt(at), values)
					if err != nil {
						t.Error(err)
						return
					}
					result = fmt.Sprintf("0x%x", data)
				default:
					t.Errorf("unexpected RPC: %s", call.Method)
					return
				}
				json.NewEncoder(w).Encode(map[string]any{"jsonrpc": "2.0", "id": call.ID, "result": result})
			}))
			defer server.Close()
			a := Adapter{Client: rpc.New([]string{server.URL}, time.Second, 1<<20)}
			reader := pinnedMulticallReader{client: a.Client, address: address, pool: strings.ToLower(pool.Hex()), anchor: anchor, height: height}
			got, err := a.readLfjIndexedBins(context.Background(), reader, tc.limit)
			if tc.wantError != "" {
				if err == nil || err.Error() != tc.wantError || len(got) != 0 {
					t.Fatalf("expected %s, got %v and %v", tc.wantError, err, got)
				}
				return
			}
			var want []domain.LfjBin
			for _, id := range ids {
				want = append(want, domain.LfjBin{ID: id, Reserve0: domain.Amount(fmt.Sprint(id)), Reserve1: "2", TotalShares: "3"})
			}
			if err != nil || !reflect.DeepEqual(got, want) || storageReads.Load() != 5 || aggregates.Load() != 3 {
				t.Fatalf("indexed calls=%d/%d bins=%v err=%v", storageReads.Load(), aggregates.Load(), got, err)
			}
		})
	}
}

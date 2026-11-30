package evm

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"
	"xone/chain-parser-go/internal/rpc"
)

func TestV3MulticallTicksBindHeightAndOrder(t *testing.T) {
	address, _ := v3MulticallDeployment("evm:42161")
	pool := "0x" + strings.Repeat("ab", 20)
	hash := "0x" + strings.Repeat("12", 32)
	const height = 528427149
	const count = 2
	const words = 8
	tick := func(value int) string { return fmt.Sprintf("%064x", value) + strings.Repeat("0", 7*64) }
	header := fmt.Sprintf("%064x%064x%064x%064x%064x", height, 64, count, 64, 352)
	entryLength := fmt.Sprintf("%064x", 32*words)
	response := "0x" + header + entryLength + tick(60) + entryLength + tick(70)
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, req *http.Request) {
		var body struct {
			Method string
			Params []map[string]any
		}
		if err := json.NewDecoder(req.Body).Decode(&body); err != nil {
			t.Error(err)
			return
		}
		if body.Method != "eth_call" || len(body.Params) != 2 ||
			body.Params[0]["to"] != address || body.Params[1]["blockHash"] != hash || body.Params[1]["requireCanonical"] != true {
			t.Errorf("wrong fixed-hash call: %+v", body)
			return
		}
		data, ok := body.Params[0]["data"].(string)
		want := "0x252dba42" + fmt.Sprintf("%064x%064x%064x%064x", 32, 2, 64, 224)
		for _, index := range []int32{-6, 3} {
			want += strings.Repeat("0", 24) + pool[2:] + fmt.Sprintf("%064x%064x", 64, 36) +
				"f30dba93" + signedArg(index) + strings.Repeat("0", 56)
		}
		if !ok || data != want {
			t.Errorf("wrong ordered ticks: %q", data)
			return
		}
		fmt.Fprintf(w, `{"jsonrpc":"2.0","id":1,"result":%q}`, response)
	}))
	defer server.Close()
	reader := v3MulticallReader{client: rpc.New([]string{server.URL}, time.Second, 8192), address: address,
		pool: pool, anchor: map[string]any{"blockHash": hash, "requireCanonical": true}, height: height}
	values, err := reader.readTicks(context.Background(), []int32{-6, 3}, words)
	if err != nil || len(values) != count || values[0][31] != 60 || values[1][31] != 70 {
		t.Fatalf("wrong tick results: %v %v", values, err)
	}
	calls := []multicallView{{words: words}, {words: words}}
	if _, err := decodePinnedMulticall(response, height+1, calls, "V3_TICK_MULTICALL"); err == nil || err.Error() != "V3_TICK_MULTICALL_ANCHOR" {
		t.Fatalf("wrong execution height: %v", err)
	}
	badOffset := "0x" + header[:4*64] + fmt.Sprintf("%064x", 64) + response[2+5*64:]
	if _, err := decodePinnedMulticall(badOffset, height, calls, "V3_TICK_MULTICALL"); err == nil || err.Error() != "V3_TICK_MULTICALL_LAYOUT" {
		t.Fatalf("wrong result order: %v", err)
	}
}

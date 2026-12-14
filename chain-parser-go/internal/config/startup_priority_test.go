package config

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"xone/chain-parser-go/internal/domain"
)

func TestStartupPriorityConfig(t *testing.T) {
	const fixture = "../../config/config-test.yaml"
	original, err := Load(fixture, "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	ch := original.Config.Chains[0]
	encoded, err := json.Marshal(ch)
	if err != nil || ch.StartupPriority != nil || strings.Contains(string(encoded), "startup_priority") {
		t.Fatal("priority changed the default configuration")
	}
	raw, err := os.ReadFile(fixture)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "priority.yaml")
	load := func(field string) (*Snapshot, error) {
		t.Helper()
		const anchor = `"key": "evm:31337"`
		doc := strings.Replace(string(raw), anchor, anchor+","+field, 1)
		if err := os.WriteFile(path, []byte(doc), 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "chain-parser-go")
	}
	token := "0x" + strings.Repeat("ab", 20)
	singleton := token + "/0x" + strings.Repeat("cd", 32)
	const key = `"startup_priority":`
	const protocols = `{"protocols":["uniswap-v3","uniswap-v2"]}`
	for _, field := range []string{
		key + "null", key + "{}", key + "[]", strings.ToUpper(key) + protocols,
		key + protocols + "," + strings.ToUpper(key) + "null",
		key + `{"core_tokens":[]}`, key + `{"protocols":null,"recent_pools":null}`,
		key + `{"protocols":["uniswap-v2"],"Protocols":["uniswap-v3"]}`,
		key + `{"protocols":["uniswap-v2","uniswap-v2"]}`,
		key + `{"protocols":["unknown"]}`, key + `{"protocols":["orca-whirlpools-static"]}`,
		key + `{"core_tokens":[null]}`, key + `{"recent_pools":[false]}`,
		key + `{"recent_pools":["` + token + `/0x00"]}`,
		key + `{"core_tokens":["` + domain.SingletonZeroAddress + `"]}`,
		key + `{"core_tokens":["` + strings.ToUpper(token) + `"]}`,
		key + `{"recent_pools":["` + token + `","` + token + `"]}`,
	} {
		if _, err := load(field); err == nil {
			t.Fatalf("accepted invalid priority %s", field)
		}
	}
	cfg, err := load(key + `{"core_tokens":["` + token + `"],"recent_pools":["` + singleton + `","` + token + `"]}`)
	if err != nil {
		t.Fatal(err)
	}
	got := cfg.Config.Chains[0]
	if len(got.Pools) != 0 || got.StartupPriority == nil ||
		!slices.Equal(got.StartupPriority.RecentPools, []string{singleton, token}) ||
		!slices.Equal(got.StartupPriority.CoreTokens, []string{token}) {
		t.Fatal("priority changed catalog or lost order")
	}
	cfg, err = load(key + protocols)
	if err != nil {
		t.Fatal(err)
	}
	if !slices.Equal(cfg.Config.Chains[0].StartupPriority.Protocols, []string{"uniswap-v3", "uniswap-v2"}) ||
		cfg.PublicHash == original.PublicHash || cfg.EconomicHash == original.EconomicHash {
		t.Fatal("priority missing from chain configuration or hashes")
	}
	cfg.Config.Service.Role = "analytics"
	if err := cfg.Config.Validate("chain-parser-go"); err == nil {
		t.Fatal("analytics accepted online startup priority")
	}
}

func TestStartupPriorityListLimit(t *testing.T) {
	hints := make([]string, 1025)
	for i := range hints {
		hints[i] = fmt.Sprintf("0x%040x", i+1)
	}
	p := StartupPriority{RecentPools: hints[:1024]}
	if !p.valid() {
		t.Fatal("maximum size rejected")
	}
	p.RecentPools = hints
	if p.valid() {
		t.Fatal("unbounded startup hints")
	}
}

package config

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestMaxInitialPoolDeferralsConfig(t *testing.T) {
	const fixture = "../../config/config-dev.yaml"
	const key = `"max_initial_pool_deferrals":`
	const budget = `"baseline_attempt_budget_ms":5000`
	raw, err := os.ReadFile(fixture)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "deferrals.yaml")
	load := func(fields string) (*Snapshot, error) {
		t.Helper()
		const anchor = `"key": "evm:1"`
		doc := strings.Replace(string(raw), anchor, anchor+","+fields, 1)
		if err := os.WriteFile(path, []byte(doc), 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "chain-parser-go")
	}
	original, err := load(budget)
	if err != nil {
		t.Fatal(err)
	}
	ch := original.Config.Chains[0]
	encoded, err := json.Marshal(ch)
	if err != nil || ch.MaxInitialPoolDeferrals != nil || strings.Contains(string(encoded), key) {
		t.Fatal("deferrals must be opt-in")
	}
	if _, err := load(key + "1"); err == nil {
		t.Fatal("deferral without an attempt budget")
	}
	for _, field := range []string{
		key + "0", key + "32", key + "-1", key + "null", key + "1.0", key + "1.5",
		key + "true", key + `"1"`, strings.ToUpper(key) + "1", key + "1," + strings.ToUpper(key) + "null",
	} {
		if _, err := load(budget + "," + field); err == nil {
			t.Fatalf("accepted %s", field)
		}
	}
	for value, want := range map[string]uint64{"1": 1, "31": 31} {
		cfg, err := load(budget + "," + key + value)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.Config.Chains[0].MaxInitialPoolDeferrals; got == nil || *got != want ||
			cfg.PublicHash == original.PublicHash || cfg.EconomicHash == original.EconomicHash {
			t.Fatalf("deferral limit %s missing from config or hashes", value)
		}
	}
}

func TestMaxInitialPoolDeferralsRequiresStaticEVMOwner(t *testing.T) {
	s, err := Load("../../config/config-dev.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	c := s.Config
	ch := &c.Chains[0]
	ch.BaselineAttemptBudgetMS = new(uint64(5000))
	ch.MaxInitialPoolDeferrals = new(uint64(1))
	ch.DynamicCatalog = &DynamicCatalogConfig{}
	if err := c.Validate(c.Service.Name); err == nil || err.Error() != "CHAIN_MAX_INITIAL_POOL_DEFERRALS_INVALID" {
		t.Fatal("dynamic catalog", err)
	}
	ch.DynamicCatalog = nil
	ch.Pools = nil
	if err := c.Validate(c.Service.Name); err == nil || err.Error() != "CHAIN_MAX_INITIAL_POOL_DEFERRALS_INVALID" {
		t.Fatal("empty static scope", err)
	}
}

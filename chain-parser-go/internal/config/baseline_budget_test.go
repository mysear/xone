package config

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBaselineAttemptBudgetMS(t *testing.T) {
	const fixture = "../../config/config-test.yaml"
	original, err := Load(fixture, "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	if original.Config.Chains[0].BaselineAttemptBudgetMS != nil {
		t.Fatal("omitted budget changed owner defaults")
	}
	raw, err := os.ReadFile(fixture)
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "budget.yaml")
	load := func(field string) (*Snapshot, error) {
		t.Helper()
		const anchor = `"key": "evm:31337"`
		doc := strings.Replace(string(raw), anchor, anchor+","+field, 1)
		if err := os.WriteFile(path, []byte(doc), 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "chain-parser-go")
	}
	const key = `"baseline_attempt_budget_ms":`
	for _, field := range []string{
		key + "null", key + "0", key + "9223372036855", key + "1.0",
		strings.ToUpper(key) + "1", key + `1,"baseline_attempt_BUDGET_ms":null`,
	} {
		if _, err := load(field); err == nil || err.Error() != "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID" {
			t.Fatalf("%s: %v", field, err)
		}
	}
	for _, value := range []string{"-1", "false", `"1"`, "1.5"} {
		if _, err := load(key + value); err == nil {
			t.Fatalf("accepted %s", value)
		}
	}
	for value, want := range map[string]uint64{"1": 1, "9223372036854": 9223372036854} {
		cfg, err := load(key + value)
		if err != nil {
			t.Fatal(err)
		}
		if got := cfg.Config.Chains[0].BaselineAttemptBudgetMS; got == nil || *got != want {
			t.Fatalf("budget not preserved for %s", value)
		}
		if cfg.PublicHash == original.PublicHash || cfg.EconomicHash == original.EconomicHash {
			t.Fatal("budget missing from chain configuration hashes")
		}
	}
}

func TestBaselineAttemptBudgetOwners(t *testing.T) {
	s, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	ms := uint64(2500)
	c := s.Config
	ch := &c.Chains[0]
	ch.BaselineAttemptBudgetMS = &ms
	c.Service.Role = "analytics"
	if err := c.Validate(c.Service.Name); err == nil || err.Error() != "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID" {
		t.Fatal("analytics budget", err)
	}
	c.Service.Role = "online"
	c.Service.Name, c.State.Engine = "chain-parser-rust", "rocksdb"
	ch.Key, ch.Owner, ch.Genesis, ch.Confirmation = "solana:localnet", c.Service.Name, "localnet", "finalized"
	if err := c.Validate(c.Service.Name); err != nil {
		t.Fatal("Solana RPC budget", err)
	}
	router := solanaProfileRouterConfig(t).Config
	router.Chains[0].BaselineAttemptBudgetMS = &ms
	if err := router.Validate("dex-router"); err == nil || err.Error() != "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID" {
		t.Fatal("router budget", err)
	}
}

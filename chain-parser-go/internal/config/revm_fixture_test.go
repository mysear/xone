package config

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func localRevmConfig(t *testing.T) Config {
	t.Helper()
	c := solanaProfileRouterConfig(t).Config
	c.Simulation = Simulation{Backend: "revm-fixture", MaxGas: 15000000, MaxReads: 4096, TimeoutMS: 1000, AllowedTargets: []string{"0x0000000000000000000000000000000000000001"}, StateFile: "fixtures/evm-state.json", MaxStateBytes: 8388608, MaxInstructions: 2000000, MaxMemoryBytes: 67108864, Concurrency: 2}
	return c
}

func TestEVMWorkerDigestPin(t *testing.T) {
	raw, err := json.Marshal(localRevmConfig(t))
	if err != nil {
		t.Fatal(err)
	}
	if strings.Contains(string(raw), "evm_worker_sha256") {
		t.Fatal("default configuration must omit worker pin")
	}
	path := filepath.Join(t.TempDir(), "worker.yaml")
	load := func(extra string) (*Snapshot, error) {
		t.Helper()
		data := strings.Replace(string(raw), `"simulation":{`, `"simulation":{`+extra, 1)
		if err := os.WriteFile(path, []byte(data), 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "dex-router")
	}
	base, err := load("")
	if err != nil {
		t.Fatal(err)
	}
	pin := strings.Repeat("ab09", 16)
	pinned, err := load(`"evm_worker_sha256":"` + pin + `",`)
	if err != nil {
		t.Fatal(err)
	}
	if got := pinned.Config.Simulation.EVMWorkerSHA256; got == nil || *got != pin || pinned.EconomicHash == base.EconomicHash {
		t.Fatal("worker pin missing from router configuration or economic hash")
	}
	for _, field := range []string{
		`"evm_worker_sha256":null,`, `"evm_worker_sha256":"",`, `"evm_worker_sha256":42,`,
		`"evm_worker_sha256":"` + pin[:63] + `",`, `"evm_worker_sha256":"` + strings.ToUpper(pin) + `",`,
		`"evm_worker_sha256":"g` + pin[1:] + `",`, `"EVM_WORKER_SHA256":"` + pin + `",`,
	} {
		if _, err := load(field); err == nil {
			t.Fatalf("accepted invalid worker pin %s", field)
		}
	}
	disabled := solanaProfileRouterConfig(t).Config
	disabled.Simulation.EVMWorkerSHA256 = &pin
	if disabled.Validate("dex-router") == nil {
		t.Fatal("disabled backend accepted worker pin")
	}
	parser, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	parser.Config.Simulation.EVMWorkerSHA256 = &pin
	if parser.Config.Validate("chain-parser-go") == nil {
		t.Fatal("parser accepted worker pin")
	}
}

func TestLocalRevmConfigurationExplicitBoundsAndDisabledIsolation(t *testing.T) {
	c := localRevmConfig(t)
	if err := c.Validate("dex-router"); err != nil {
		t.Fatal(err)
	}
	for _, mutate := range []func(*Simulation){
		func(s *Simulation) { s.StateFile = "" }, func(s *Simulation) { s.RPCURL = "http://127.0.0.1:8545" },
		func(s *Simulation) { s.MaxStateBytes = 0 }, func(s *Simulation) { s.MaxStateBytes = 16777217 },
		func(s *Simulation) { s.MaxInstructions = 0 }, func(s *Simulation) { s.MaxInstructions = 100000001 },
		func(s *Simulation) { s.MaxMemoryBytes = 0 }, func(s *Simulation) { s.MaxMemoryBytes = 67108865 },
		func(s *Simulation) { s.Concurrency = 0 }, func(s *Simulation) { s.Concurrency = 9 },
		func(s *Simulation) { s.AllowedTargets = nil }, func(s *Simulation) { s.AllowedTargets = []string{"invalid"} },
		func(s *Simulation) { s.AllowedTargets = []string{"0x0000000000000000000000000000000000000000"} },
		func(s *Simulation) { s.AllowedTargets = append(s.AllowedTargets, s.AllowedTargets[0]) },
		func(s *Simulation) { s.Backend = "disabled" }, func(s *Simulation) { s.Backend = "evm-rpc" },
	} {
		q := localRevmConfig(t)
		mutate(&q.Simulation)
		if q.Validate("dex-router") == nil {
			t.Fatal("invalid local EVM execution settings accepted", q.Simulation)
		}
	}
}

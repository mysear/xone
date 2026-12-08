package main

import (
	"testing"

	"xone/chain-parser-go/internal/config"
)

func TestFixedHistoryRequiresLoopbackBaseSlipstream(t *testing.T) {
	var cfg config.Snapshot
	cfg.Config.Service.Role = "online"
	cfg.Config.Service.Mode = "rpc"
	cfg.Config.Control.Backend = "disabled"
	cfg.Config.Journal.Transport = "http-development"
	cfg.Config.API.Listen = "127.0.0.1:10001"
	chain := config.Chain{Key: "evm:8453", Confirmation: "finalized", BlockIntegrity: "known-evm-native-commitments-v2", SlipstreamStateProof: true,
		RPCURLs: []string{"http://127.0.0.1:10002"}, DynamicCatalog: &config.DynamicCatalogConfig{
			Sources: []config.FactoryDeployment{{Version: "aerodrome-slipstream"}},
		}}
	cfg.Config.Chains = []config.Chain{chain}
	cfg.Config.History = config.History{Enabled: true, MaxShare: 0.15, EVMRPCURLs: map[string][]string{
		chain.Key: {"http://127.0.0.1:10003", "http://127.0.0.1:10004"},
	}}
	if _, _, err := localOwnerEndpoints(&cfg, 0); err == nil {
		t.Fatal("ordinary probe command accepted a history worker")
	}
	if _, sources, err := localOwnerEndpoints(&cfg, 48157126); err != nil || len(sources) != 1 || !sources[chain.RPCURLs[0]] {
		t.Fatalf("loopback acceptance controls = %v, error = %v", sources, err)
	}
	for _, bad := range []string{"https://example.org", "http://127.0.0.1:10003/"} {
		cfg.Config.History.EVMRPCURLs[chain.Key][1] = bad
		if _, _, err := localOwnerEndpoints(&cfg, 48157126); err == nil {
			t.Fatalf("accepted invalid history witness %s", bad)
		}
	}
}

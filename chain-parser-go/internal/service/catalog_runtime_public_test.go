package service

import (
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

func TestPublicEthereumFactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Ethereum mainnet RPC")
	}
	const (
		chain   = "evm:1"
		genesis = "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"
		block   = "0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80"
		tx      = "0xb66f15f60a52cb22cb632189767adb91a7233c1f1789a227c8fac064b4a8457d"
		pool    = "0x8ea98d30f1af4d5f5fdf27db81dee9a2bcebf76b"
		height  = 26514149
	)
	anchor := ingest.CatalogAnchor{Chain: chain, Height: height, Hash: block, Generation: 1}
	fence := CatalogFence{1, 1, 1, 1}
	namespace := ingest.CatalogOnline
	var firstAdmission [3]string
	for _, endpoint := range []string{"ethereum-rpc.publicnode.com", "eth.drpc.org"} {
		t.Run(endpoint, func(t *testing.T) {
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
			defer cancel()
			client := rpc.New([]string{"https://" + endpoint}, 10*time.Second, 16<<20)
			probe := config.ProviderProbeConfig{
				HistoricalHeight: height, HistoricalHash: block, Account: catalogAddr(1 << 16),
				TimeoutMS: 30000, IntervalMS: 1000, MaxBackoffMS: 4000, MaxAgeMS: 120000, MaxProviders: 1,
			}
			providers, err := NewProviderRuntime(client, chain, genesis, probe)
			if err != nil {
				t.Fatal(err)
			}
			if err := providers.Refresh(ctx); err != nil {
				t.Fatal(err)
			}
			root := t.TempDir()
			archive, err := ingest.OpenArchive(filepath.Join(root, "raw"), ingest.ArchiveLimits{MaxBytes: 64 << 20, MaxRecords: 64, MaxRecordBytes: 16 << 20})
			if err != nil {
				t.Fatal(err)
			}
			defer archive.Close()
			options := CatalogRuntimeOptions{
				Path: filepath.Join(root, "catalog"), Chain: nativeServiceChain(chain, genesis),
				Client: client, Providers: providers, Archive: archive,
				CheckFence: func(ctx context.Context, _ CatalogFence) error { return ctx.Err() },
				Config: config.DynamicCatalogConfig{
					TimeoutMS: 30000, MaxCandidates: 16, MaxPools: 16, MaxBytes: 16 << 20, MaxReceipts: 4096, MaxLogs: 10000,
					Sources: []config.FactoryDeployment{{
						Address: "0x1f98431c8ad98523631ae4a59f267346ea31f984", Version: ingest.UniswapV3Factory,
						ProvenanceID: "uniswap-v3-ethereum-original", Since: 12369621,
						FactoryCodeSHA256:   "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
						PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialUniswapV3Pool076},
						MaxInitializedTicks: 128, MaxSteps: 256,
					}},
				},
			}
			runtime, err := OpenCatalogRuntime(options)
			if err != nil {
				t.Fatal(err)
			}
			defer runtime.Close()
			if err := runtime.Begin(ctx, anchor, fence); err != nil {
				t.Fatal("begin:", err, providers.Snapshot())
			}
			candidates, err := runtime.DiscoverHeight(ctx, namespace, height)
			if err != nil || len(candidates) != 1 {
				t.Fatalf("discover: %v, %v", candidates, err)
			}
			candidate := candidates[0]
			if candidate.Pool != pool || candidate.TransactionHash != tx || candidate.TransactionIndex != 51 || candidate.LogIndex != 143 || candidate.Fee != 100 || candidate.TickSpacing != 1 {
				t.Fatalf("unexpected candidate: %+v", candidate)
			}
			if runtime.CatalogSnapshot(namespace).Ready {
				t.Fatal("a creation event alone published a ready catalog")
			}
			if err := runtime.Admit(ctx, namespace, candidates); err != nil {
				t.Fatal("admit:", err)
			}
			admitted := runtime.CatalogSnapshot(namespace)
			if !admitted.Ready || len(admitted.Entries) != 1 {
				t.Fatal("missing admission:", admitted.LastError)
			}
			entry := admitted.Entries[0]
			if entry.Admission.Candidate != candidate || entry.Admission.StateDigest == "" || entry.TemplateBinding == nil || entry.TemplateBinding.ActualRuntimeSHA256 == "" {
				t.Fatal("missing candidate, state, or code binding")
			}
			binding := [3]string{candidate.ID, entry.Admission.StateDigest, entry.TemplateBinding.ActualRuntimeSHA256}
			if firstAdmission == ([3]string{}) {
				firstAdmission = binding
			} else if binding != firstAdmission {
				t.Fatalf("provider admission differs: %v, want %v", binding, firstAdmission)
			}
			if err := runtime.Close(); err != nil {
				t.Fatal(err)
			}
			restored, err := OpenCatalogRuntime(options)
			if err != nil {
				t.Fatal(err)
			}
			defer restored.Close()
			if restored.CatalogSnapshot(namespace).Ready {
				t.Fatal("reopened directory was ready before validation")
			}
			if err := restored.Revalidate(ctx, anchor, fence); err != nil {
				t.Fatal("revalidate:", err)
			}
			replayed := restored.CatalogSnapshot(namespace)
			if !replayed.Ready || len(replayed.Entries) != 1 || replayed.Entries[0].Admission != entry.Admission {
				t.Fatalf("replayed admission differs: %+v", replayed)
			}
			t.Logf("pool=%s state=%s runtime=%s raw=%s", pool, binding[1], binding[2], candidate.Raw.Digest)
		})
	}
}

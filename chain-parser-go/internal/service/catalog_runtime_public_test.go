package service

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/ingest"
	"xone/chain-parser-go/internal/rpc"
)

type publicFactorySample struct {
	deployment                config.FactoryDeployment
	height, txIndex, logIndex uint64
	block, tx, pool, ordinal  string
	fee                       uint32
	binStep                   uint32
	tickSpacing               int32
	poolCodeSHA256            string
	poolProtocol              string
	liquidity                 *publicLfjLiquidity
}

type publicLfjLiquidity struct {
	height   uint64
	hash     string
	reserves [2]domain.Amount
	bins     int
	digest   string
}

func TestPublicEthereumFactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Ethereum mainnet RPC")
	}
	const (
		chain   = "evm:1"
		genesis = "0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3"
	)
	testPublicFactoryAdmission(t, chain, genesis, []string{"ethereum-rpc.publicnode.com", "eth.drpc.org"}, []publicFactorySample{
		{
			deployment: config.FactoryDeployment{
				Address: "0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f", Version: ingest.UniswapV2Factory,
				ProvenanceID:      "uniswap-v2-ethereum-original",
				FactoryCodeSHA256: "3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321",
				PoolCodeSHA256:    "8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4",
			},
			height: 26514620, txIndex: 127, logIndex: 461, ordinal: "528934",
			block: "0x04862a175c97cf287915662452bacdc65635853bceaeb9099ba07038db712ea3",
			tx:    "0x2ec09e3c6924fcdbc6243c10550708a19fa8580958e51c77da4c399511539628",
			pool:  "0x92f84ee111ea999a88655f77843ba36534dfecca",
		},
		{
			deployment: config.FactoryDeployment{
				Address: "0x1f98431c8ad98523631ae4a59f267346ea31f984", Version: ingest.UniswapV3Factory,
				ProvenanceID: "uniswap-v3-ethereum-original", Since: 12369621,
				FactoryCodeSHA256:   "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
				PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialUniswapV3Pool076},
				MaxInitializedTicks: 128, MaxSteps: 256,
			},
			height: 26514149, txIndex: 51, logIndex: 143, fee: 100, tickSpacing: 1,
			block: "0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80",
			tx:    "0xb66f15f60a52cb22cb632189767adb91a7233c1f1789a227c8fac064b4a8457d",
			pool:  "0x8ea98d30f1af4d5f5fdf27db81dee9a2bcebf76b",
		},
	})
}

func TestPublicBaseFactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Base mainnet RPC")
	}
	const (
		chain   = "evm:8453"
		genesis = "0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd"
	)
	testPublicFactoryAdmission(t, chain, genesis, []string{"mainnet.base.org", "base.gateway.tenderly.co"}, []publicFactorySample{{
		deployment: config.FactoryDeployment{
			Address: "0x33128a8fc17869897dce68ed026d694621f6fdfd", Version: ingest.UniswapV3Factory,
			ProvenanceID: "uniswap-v3-base-original", Since: 1371680,
			FactoryCodeSHA256:   "8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c",
			PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialUniswapV3Pool076},
			MaxInitializedTicks: 128, MaxSteps: 256,
		},
		height: 63467852, txIndex: 27, logIndex: 209, fee: 10000, tickSpacing: 200,
		block:          "0xd6111bc3dbf54851e3e65bc9e7b963d537ebc13f98d22897ed09eb4c501c13e6",
		tx:             "0xce23732520bfac67812d4298a866787e4637490258f266a4c18b4077b68c9c52",
		pool:           "0x93777dc499bba92da3df070b3c7bc77a8f428421",
		poolCodeSHA256: "ad73123b8346d41a34b6cbc762395869017857caa3bbbe35cf00e15a05c2b3e8",
	}})
}

func TestPublicAerodromeV2FactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Base mainnet RPC")
	}
	testPublicFactoryAdmission(t, "evm:8453", "0xf712aa9241cc24369b143cf6dce85f0902a9731e70d66818a3a5845b296c73dd",
		[]string{"mainnet.base.org", "base.gateway.tenderly.co"}, []publicFactorySample{{
			deployment: config.FactoryDeployment{
				Address: "0x420dd381b31aef6683db6b902084cb0ffece40da", Version: ingest.AerodromeV2Factory,
				ProvenanceID:                 "aerodrome-v2-base-original",
				FactoryCodeSHA256:            "103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935",
				PoolCodeSHA256:               "286e41d55e4b2dfea60a0917e82134b7c2922c11a17bd93fa43943c26ef0f7a5",
				PoolImplementation:           "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
				PoolImplementationCodeSHA256: "20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df",
			},
			height: 3647441, txIndex: 7, logIndex: 113, ordinal: "121",
			block: "0xa8a7a8ee9753a39caee8ee229d56d03a32c8ce8ea3f97c84789546523420ec58",
			tx:    "0x913e467aaf17e9bbe2ddfc35b2d35021e48e22df9ad6910d697e6f6a372cc0f2",
			pool:  "0xcdac0d6c6c59727a65f871236188350531885c43", poolProtocol: "aerodrome-v2-volatile",
		}})
}

func TestPublicVelodromeV2FactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live OP Mainnet RPC")
	}
	testPublicFactoryAdmission(t, "evm:10", "0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b",
		[]string{"optimism.gateway.tenderly.co", "optimism.drpc.org"}, []publicFactorySample{{
			deployment: config.FactoryDeployment{
				Address: "0xf1046053aa5682b4f9a81b5481394da16be5ff5a", Version: ingest.VelodromeV2Factory,
				ProvenanceID:                 "velodrome-v2-optimism-original",
				FactoryCodeSHA256:            "c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292",
				PoolCodeSHA256:               "0d8ec699b570e458378e593547d814ae86037f5f895b09963c778325b8b607cc",
				PoolImplementation:           "0x95885af5492195f0754be71ad1545fe81364e531",
				PoolImplementationCodeSHA256: "da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3",
			},
			height: 109523217, txIndex: 12, logIndex: 102, ordinal: "456",
			block: "0x725f61b92d15c0464b3accc8454b78cead0c0c940e46d70d83d7e3cab3e3f985",
			tx:    "0xb59b0210adfc75272a0731dd501dd64be37b87e75bad86fed0df7a6ad6e84de8",
			pool:  "0xf4f2657ae744354baca871e56775e5083f7276ab", poolProtocol: "velodrome-v2-volatile",
		}})
}

func TestPublicOptimismFactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live OP Mainnet RPC")
	}
	testPublicFactoryAdmission(t, "evm:10", "0x7ca38a1916c42007829c55e69d3e9a73265554b586a499015373241b8a3fa48b",
		[]string{"optimism.drpc.org", "optimism.gateway.tenderly.co"}, []publicFactorySample{{
			deployment: config.FactoryDeployment{
				Address: "0x1f98431c8ad98523631ae4a59f267346ea31f984", Version: ingest.UniswapV3Factory,
				ProvenanceID:        "uniswap-v3-optimism-original",
				FactoryCodeSHA256:   "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
				PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialUniswapV3Pool076},
				MaxInitializedTicks: 128, MaxSteps: 256,
			},
			height: 160079821, txIndex: 24, logIndex: 38, fee: 3000, tickSpacing: 60,
			block:          "0x70165ec646831da19ba1d978e623614a87513f8eb4fb9fc218db8bc9c7e1adf3",
			tx:             "0xe8b4ff2090c98267e801160783348605b85e7a89a26f8aaab4a0ed25f213039c",
			pool:           "0x19ad42fc33e7975bdde67005a6edfbe3a7e85595",
			poolCodeSHA256: "0094a74f13c38dc68d586560f971a8f2447befec85f0e6dc5b4904a03d82a64c",
		}})
}

func TestPublicPolygonFactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Polygon PoS mainnet RPC")
	}
	testPublicFactoryAdmission(t, "evm:137", "0xa9c28ce2141b56c474f1dc504bee9b01eb1bd7d1a507580d5519d4437a97de1b",
		[]string{"polygon.drpc.org", "rpc-mainnet.matic.quiknode.pro"}, []publicFactorySample{{
			deployment: config.FactoryDeployment{
				Address: "0x1f98431c8ad98523631ae4a59f267346ea31f984", Version: ingest.UniswapV3Factory,
				ProvenanceID: "uniswap-v3-polygon-original", Since: 22757547,
				FactoryCodeSHA256:   "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
				PoolTemplate:        &config.V3PoolTemplateConfig{Profile: config.OfficialUniswapV3Pool076},
				MaxInitializedTicks: 128, MaxSteps: 256,
			},
			height: 98088499, txIndex: 52, logIndex: 573, fee: 10000, tickSpacing: 200,
			block:          "0x8214cae35010833aeae4334ee8c7f6de2e94e04f8fee9f8e6d72f9294b80772b",
			tx:             "0x9171e7c14c15da8839cea5a49692f293deff1432391e59588132cd9120205798",
			pool:           "0x348aee207a4cab7600dc6a26f246ac079eb37eae",
			poolCodeSHA256: "e528b1f254ef13e770d2df7ece97ceed298255d55fdc3a896a9eb640b206d394",
		}})
}

func avalancheLfjSample(indexed bool) publicFactorySample {
	return publicFactorySample{
		deployment: config.FactoryDeployment{
			Address: "0x8e42f2f4101563bf679975178e880fd87d3efd4e", Version: ingest.LfjV21Factory,
			ProvenanceID: "lfj-v21-avalanche-original", FactoryCodeSHA256: "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6",
			PoolImplementation:           "0xee5a90098b270596ec35d637b30d908c862c86df",
			PoolImplementationCodeSHA256: "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c",
			Since:                        29154475,
			MaxSteps:                     8192,
			Lfj: &config.LfjDiscoveryConfig{BinReadTree: indexed, BinReadMulticall: indexed, MaxBins: 4096, TokenCodeSHA256: map[string]string{
				"0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7": "cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b",
				"0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e": "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b",
			}},
		},
		height: 29154475, txIndex: 7, logIndex: 20, ordinal: "91", binStep: 20,
		block: "0x2f2b619daadb1743b5f13ddc3db8ee7ab26dd3f5ddd1a09f31ab174842e5f986",
		tx:    "0xa3ee4c5539a0396e10c75cc0f96188e246f6e93bd77b36b5226d342966d78d39",
		pool:  "0xd446eb1660f766d533beceef890df7a69d26f7d1", poolProtocol: domain.LfjProtocol,
		poolCodeSHA256: "ef6b43510eae22a8ae8f947b74c81fe5ce9700f8ccdf3aa279e8a41f0c49afbe",
		liquidity: &publicLfjLiquidity{
			height: 29155735, hash: "0x280da44631e42c808643ce14a6e3fef90571dc942ea5531219aa0debfd8ad24a",
			reserves: [2]domain.Amount{"35346534653465345948", "2799999965"},
			// The previous link-by-link replay committed the generation-2
			// catalog anchor and complete domain.Pool via catalogPoolStateDigest.
			bins: 121, digest: "0x3137bcb1c2fc9a58c39cf33679cd70675b7d4faf0a8bb615243cadf01be57c2c",
		},
	}
}

func lfjFactoryIndexed(mixed bool, capture, setting string, configured bool) (bool, error) {
	if mixed {
		// Mixed-window diagnostics have their own multicall switch.
		return false, nil
	}
	if !configured {
		// Preserve the link-by-link requests expected by existing replay consumers.
		return capture == "", nil
	}
	switch setting {
	case "0":
		return false, nil
	case "1":
		return true, nil
	default:
		return false, fmt.Errorf("XONE_LFJ_BIN_TREE must be 0 or 1")
	}
}

func TestFactoryRPCLfjIndexSelection(t *testing.T) {
	for _, tc := range []struct {
		name, capture, setting string
		configured, mixed      bool
		indexed, invalid       bool
	}{
		{name: "default", indexed: true},
		{name: "legacy-capture", capture: "trace"},
		{name: "indexed-capture", capture: "trace", setting: "1", configured: true, indexed: true},
		{name: "legacy-explicit", setting: "0", configured: true},
		{name: "legacy-capture-explicit", capture: "trace", setting: "0", configured: true},
		{name: "mixed", setting: "1", configured: true, mixed: true},
		{name: "mixed-capture", capture: "trace", mixed: true},
		{name: "empty", configured: true, invalid: true},
		{name: "unknown", setting: "2", configured: true, invalid: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			indexed, err := lfjFactoryIndexed(tc.mixed, tc.capture, tc.setting, tc.configured)
			if (err != nil) != tc.invalid || indexed != tc.indexed {
				t.Fatalf("indexed=%t err=%v", indexed, err)
			}
		})
	}
}

func TestFactoryRPCLfjReadModes(t *testing.T) {
	for _, indexed := range []bool{false, true} {
		sample := avalancheLfjSample(indexed)
		pool, ok := sample.deployment.LfjPool(sample.pool, "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7",
			"0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e", sample.binStep)
		if !ok || pool.Lfj == nil || !pool.Lfj.ParallelBinTraversal ||
			pool.Lfj.BinReadTree != indexed || pool.Lfj.BinReadMulticall != indexed {
			t.Fatalf("unexpected LFJ discovery configuration for indexed=%t", indexed)
		}
	}
}

func TestPublicAvalancheLfjV21FactoryAdmission(t *testing.T) {
	if os.Getenv("XONE_PUBLIC_EVM_FACTORY") != "1" {
		t.Skip("requires live Avalanche C-Chain RPC")
	}
	chain, genesis := "evm:43114", "0x31ced5b9beb7f8782b014660da0cb18cc409f121f408186886e1ca3e8eeca96b"
	endpoints := []string{"docs-demo.avalanche-mainnet.quiknode.pro/ext/bc/C/rpc", "api.avax.network/ext/bc/C/rpc"}
	mixed := os.Getenv("XONE_LFJ_MIXED_WINDOW") == "1"
	setting, configured := os.LookupEnv("XONE_LFJ_BIN_TREE")
	indexed, err := lfjFactoryIndexed(mixed, os.Getenv("XONE_LFJ_RPC_CAPTURE"), setting, configured)
	if err != nil {
		t.Fatal(err)
	}
	sample := avalancheLfjSample(indexed)
	if mixed {
		t.Run("mixed-window-state", func(t *testing.T) {
			const height = 33000000
			const blockHash = "0xbb88edda33c3cbb82b5e6d48b844ccd20e8ce80d854bcc7cf41279ebe103765f"
			pool, ok := sample.deployment.LfjPool(sample.pool, "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7",
				"0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e", sample.binStep)
			if !ok {
				t.Fatal("invalid LFJ pool configuration")
			}
			pool.Lfj.BinReadMulticall = os.Getenv("XONE_LFJ_BIN_MULTICALL") == "1"
			reader := rpc.New([]string{"https://avalanche-mainnet.gateway.tenderly.co", "https://" + endpoints[0]}, 9*time.Minute, 16<<20)
			if err := reader.SetPolicy(rpc.Policy{
				MaxAttempts: 9, BaseBackoff: 300 * time.Millisecond, MaxBackoff: 2 * time.Second,
				AttemptTimeout: 5 * time.Second, RequestsPerSecond: 6, Burst: 3, MaxRateWait: 10 * time.Second,
			}); err != nil {
				t.Fatal(err)
			}
			recordPublicLfjRPC(t, reader, blockHash)
			adapter := evm.Adapter{Client: reader, Chain: config.Chain{Key: chain, Pools: []config.PoolConfig{pool}}}
			block, pools, err := adapter.ReadState(context.Background(), fmt.Sprintf("0x%x", height), false)
			if err != nil {
				t.Fatal(err)
			}
			if block.Hash != blockHash || len(pools) != 1 || pools[0].Lfj == nil || len(pools[0].Lfj.Bins) == 0 {
				t.Fatal("LFJ state missing at the mixed quote anchor")
			}
			state, err := domain.Hash(pools[0])
			if err != nil {
				t.Fatal(err)
			}
			t.Logf("block=%d pool=%s bins=%d state=%s", height, pool.ID, len(pools[0].Lfj.Bins), state)
		})
		if !t.Failed() {
			t.Skip("mixed-window diagnostic only, no dual-source factory validation")
		}
		return
	}
	testPublicFactoryAdmission(t, chain, genesis, endpoints, []publicFactorySample{sample})
}

type factoryRPCSource struct {
	name, endpoint string
}

// Public alternatives to the defaults in each chain's fixed samples.
// Match the full endpoint so credentials in path segments are never accepted.
var factoryRPCAlternatives = map[string][]string{
	"evm:1":     {"1rpc.io/eth", "eth-mainnet.g.alchemy.com/public"},
	"evm:10":    {"mainnet.optimism.io", "optimism-rpc.publicnode.com"},
	"evm:137":   {"polygon-bor-rpc.publicnode.com", "polygon.gateway.tenderly.co"},
	"evm:8453":  {"base.drpc.org", "docs-demo.base-mainnet.quiknode.pro"},
	"evm:43114": {"public.1rpc.io/avax/c", "avalanche-c-chain-rpc.publicnode.com", "avalanche-mainnet.gateway.tenderly.co"},
}

// Only anonymous public RPCs belong in this test. Keep custom URLs out of
// subtest names and diagnostics, including errors from parsing the setting.
func factoryRPCSources(chain string, defaults []string, value string, configured bool) ([2]factoryRPCSource, error) {
	var pair [2]factoryRPCSource
	if !configured {
		if len(defaults) != len(pair) {
			return pair, fmt.Errorf("expected two default RPCs")
		}
		for i, endpoint := range defaults {
			pair[i] = factoryRPCSource{endpoint, endpoint}
		}
		return pair, nil
	}
	parts := strings.Split(value, ",")
	if len(parts) != len(pair) {
		return pair, fmt.Errorf("expected two comma-separated public HTTPS RPCs")
	}
	var first string
	for i, raw := range parts {
		endpoint, ok := strings.CutPrefix(strings.TrimSpace(raw), "https://")
		if !ok || (!slices.Contains(defaults, endpoint) && !slices.Contains(factoryRPCAlternatives[chain], endpoint)) {
			return pair, fmt.Errorf("unrecognized public HTTPS RPC %d for %s", i+1, chain)
		}
		host, _, _ := strings.Cut(endpoint, "/")
		if host == first {
			return pair, fmt.Errorf("RPCs must have distinct hostnames")
		}
		first = host
		pair[i] = factoryRPCSource{fmt.Sprintf("source-%d", i+1), endpoint}
	}
	return pair, nil
}

func TestFactoryRPCSources(t *testing.T) {
	defaults := []string{"ethereum-rpc.publicnode.com", "eth.drpc.org"}
	pair, err := factoryRPCSources("evm:1", defaults, "", false)
	if err != nil || pair[0].name != defaults[0] || pair[1].endpoint != defaults[1] {
		t.Fatal("default RPCs changed")
	}
	pair, err = factoryRPCSources("evm:1", defaults, "https://eth.drpc.org, https://eth-mainnet.g.alchemy.com/public", true)
	if err != nil || pair != [2]factoryRPCSource{{"source-1", "eth.drpc.org"}, {"source-2", "eth-mainnet.g.alchemy.com/public"}} {
		t.Fatal("custom RPCs not selected correctly")
	}
	const first = "https://eth.drpc.org"
	for _, value := range []string{
		"", first, first + ",", "," + first, first + ",https://b.org,https://c.org",
		first + "," + first, first + ",https://ETH.drpc.org:443/rpc", first + ",https://base.drpc.org",
		first + ",http://b.org", first + ",https://127.0.0.1", first + ",https://[::1]",
		first + ",https://localhost", first + ",https://rpc.local", first + ",https://bad..org",
		first + ",https://b.org:1234", first + ",https://user:secret@b.org",
		first + ",https://b.org/v2/secret", first + ",https://b.org?secret", first + ",https://b.org#secret",
		first + ",https://b.org/%zzsecret",
	} {
		if _, err := factoryRPCSources("evm:1", defaults, value, true); err == nil || strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), "https://") {
			t.Fatal("accepted invalid RPCs or disclosed an endpoint")
		}
	}
}

func factoryRPCClient(t *testing.T, endpoint string, timeout time.Duration, configured, lfj bool) *rpc.Client {
	t.Helper()
	client := rpc.New([]string{endpoint}, timeout, 16<<20)
	if configured {
		// Pace the probe and subsequent reads on the same endpoint budget.
		// Retry at the RPC layer only, never replay a failed admission.
		policy := rpc.Policy{
			RequestsPerSecond: 3, Burst: 1, MaxRateWait: 5 * time.Second,
			MaxAttempts: 3, AttemptTimeout: 8 * time.Second,
			BaseBackoff: 500 * time.Millisecond, MaxBackoff: 2 * time.Second,
		}
		if lfj {
			// The 121-bin anchor has up to eight competing single-call readers.
			// Match the mixed-window rate and allow for uneven token acquisition.
			policy.RequestsPerSecond, policy.Burst = 6, 3
			policy.MaxRateWait, policy.AttemptTimeout = time.Minute, 30*time.Second
		}
		if err := client.SetPolicy(policy); err != nil {
			t.Fatal(err)
		}
	}
	return client
}

func TestFactoryRPCPolicy(t *testing.T) {
	for _, tc := range []struct {
		name       string
		configured bool
		status     int
		attempts   int32
		class      rpc.ErrorClass
	}{
		{"default", false, http.StatusTooManyRequests, 1, rpc.RateLimited},
		{"throttled", true, http.StatusTooManyRequests, 3, rpc.RateLimited},
		{"transient", true, http.StatusBadGateway, 3, rpc.Transient},
		{"invalid-envelope", true, http.StatusOK, 1, rpc.InvalidResponse},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int32
			server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
				calls.Add(1)
				w.WriteHeader(tc.status)
			}))
			defer server.Close()
			client := factoryRPCClient(t, server.URL, 10*time.Second, tc.configured, false)
			var height string
			err := client.Call(t.Context(), "eth_blockNumber", []any{}, &height)
			obs := client.Providers()[0]
			if rpc.Classify(err) != tc.class || calls.Load() != tc.attempts ||
				tc.configured && (obs.RequestsPerSecond != 3 || obs.Burst != 1) {
				t.Fatalf("calls=%d provider=%+v err=%v", calls.Load(), obs, err)
			}
		})
	}
}

func TestFactoryRPCLfjConcurrentReads(t *testing.T) {
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		fmt.Fprint(w, `{"jsonrpc":"2.0","id":1,"result":"0x1"}`)
	}))
	defer server.Close()
	client := factoryRPCClient(t, server.URL, 3*time.Minute, true, true)
	ctx, cancel := context.WithTimeout(t.Context(), 20*time.Second)
	defer cancel()
	var readers sync.WaitGroup
	for range 8 {
		readers.Go(func() {
			for range 3 {
				var result string
				if err := client.Call(ctx, "eth_call", []any{}, &result); err != nil || result != "0x1" {
					t.Errorf("concurrent read: %s %v", result, err)
					return
				}
			}
		})
	}
	readers.Wait()
	obs := client.Providers()[0]
	if obs.Attempts != 24 || obs.BudgetRejections != 0 || obs.RequestsPerSecond != 6 || obs.Burst != 3 {
		t.Fatalf("unexpected LFJ request budget: %+v", obs)
	}
}

// These public endpoints support individual receipts but reject block receipts.
// Native receipt coverage shares one HTTP timeout across the entire block.
// Keep the per-attempt timeout and rate limit in factoryRPCClient unchanged.
func factoryReceiptBudget(chain, endpoint string, configured bool) time.Duration {
	if configured {
		switch {
		case chain == "evm:10" && endpoint == "mainnet.optimism.io":
			return 90 * time.Second
		case chain == "evm:1" && endpoint == "eth-mainnet.g.alchemy.com/public":
			return 10 * time.Minute
		}
	}
	return 0
}

func TestFactoryRPCReceiptBudget(t *testing.T) {
	for _, tc := range []struct {
		chain, endpoint string
		configured      bool
		want            time.Duration
	}{
		{"evm:10", "mainnet.optimism.io", true, 90 * time.Second},
		{"evm:1", "eth-mainnet.g.alchemy.com/public", true, 10 * time.Minute},
		{"evm:10", "mainnet.optimism.io", false, 0},
		{"evm:1", "mainnet.optimism.io", true, 0},
		{"evm:1", "eth.drpc.org", true, 0},
		{"evm:10", "optimism.gateway.tenderly.co", true, 0},
	} {
		if got := factoryReceiptBudget(tc.chain, tc.endpoint, tc.configured); got != tc.want {
			t.Fatalf("receipt budget for %s configured=%t: got %s, want %s", tc.chain, tc.configured, got, tc.want)
		}
	}
}

func testPublicFactoryAdmission(t *testing.T, chain, genesis string, endpoints []string, samples []publicFactorySample) {
	t.Helper()
	key := "XONE_PUBLIC_EVM_FACTORY_RPC_" + strings.TrimPrefix(chain, "evm:")
	value, configured := os.LookupEnv(key)
	sources, err := factoryRPCSources(chain, endpoints, value, configured)
	if err != nil {
		t.Fatalf("%s: %v", key, err)
	}
	completed := 0
	for _, sample := range samples {
		t.Run(sample.deployment.Version, func(t *testing.T) {
			anchor := ingest.CatalogAnchor{Chain: chain, Height: sample.height, Hash: sample.block, Generation: 1}
			fence := CatalogFence{1, 1, 1, 1}
			namespace := ingest.CatalogOnline
			var firstAdmission [3]string
			var firstLiquidityDigest string
			validated := 0
			for _, source := range sources {
				t.Run(source.name, func(t *testing.T) {
					endpoint := source.endpoint
					var restartDelay time.Duration
					catalogTimeout, runTimeout := 30*time.Second, 2*time.Minute
					rpcTimeout := 10 * time.Second
					native := nativeServiceChain(chain, genesis)
					if budget := factoryReceiptBudget(chain, endpoint, configured); budget > 0 {
						native.ReceiptsMode = "per-tx"
						catalogTimeout, rpcTimeout = budget, budget
						runTimeout = budget + 2*time.Minute
					}
					if sample.deployment.Lfj != nil {
						catalogTimeout, runTimeout = 4*time.Minute, 10*time.Minute
						rpcTimeout = 3 * time.Minute
					}
					if endpoint == "optimism.drpc.org" {
						// Immediate restart validation returns HTTP 429 on this public endpoint.
						restartDelay = time.Minute
					}
					ctx, cancel := context.WithTimeout(context.Background(), runTimeout+restartDelay)
					defer cancel()
					client := factoryRPCClient(t, "https://"+endpoint, rpcTimeout, configured, sample.deployment.Lfj != nil)
					if sample.liquidity != nil && endpoint == "api.avax.network/ext/bc/C/rpc" {
						recordPublicLfjRPC(t, client, sample.liquidity.hash)
					}
					probe := config.ProviderProbeConfig{
						HistoricalHeight: anchor.Height, HistoricalHash: anchor.Hash, Account: catalogAddr(1 << 16),
						TimeoutMS: 30000, IntervalMS: 1000, MaxBackoffMS: 4000, MaxAgeMS: uint64(runTimeout.Milliseconds()), MaxProviders: 1,
					}
					if configured && sample.deployment.Lfj != nil {
						// Refresh gives the historical probe half its budget. Allow
						// two 30s reads plus the remaining capability checks.
						probe.TimeoutMS = uint64((3 * time.Minute).Milliseconds())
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
						Path: filepath.Join(root, "catalog"), Chain: native,
						Client: client, Providers: providers, Archive: archive,
						CheckFence: func(ctx context.Context, _ CatalogFence) error { return ctx.Err() },
						Config: config.DynamicCatalogConfig{
							TimeoutMS: uint64(catalogTimeout.Milliseconds()), MaxCandidates: 16, MaxPools: 16, MaxBytes: 16 << 20, MaxReceipts: 4096, MaxLogs: 10000,
							Sources: []config.FactoryDeployment{sample.deployment},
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
					started := time.Now()
					candidates, err := runtime.DiscoverHeight(ctx, namespace, anchor.Height)
					elapsed := time.Since(started)
					if err != nil || len(candidates) != 1 {
						t.Fatalf("discover: %v, %v", candidates, err)
					}
					candidate := candidates[0]
					raw, err := archive.Read(candidate.Raw)
					if err != nil {
						t.Fatal(err)
					}
					var proof factoryHTTPProof
					if err := json.Unmarshal(raw, &proof); err != nil {
						t.Fatal(err)
					}
					if proof.Header.Hash != anchor.Hash || len(proof.Receipts) == 0 || len(proof.Header.Transactions) != len(proof.Receipts) {
						t.Fatal("incomplete archived factory block")
					}
					t.Logf("block=%d mode=%s transactions=%d receipts=%d discovery=%s", anchor.Height, native.ReceiptsMode, len(proof.Header.Transactions), len(proof.Receipts), elapsed)
					if candidate.Pool != sample.pool || candidate.TransactionHash != sample.tx || candidate.TransactionIndex != sample.txIndex || candidate.LogIndex != sample.logIndex || candidate.Ordinal != sample.ordinal || candidate.Fee != sample.fee || candidate.TickSpacing != sample.tickSpacing || candidate.BinStep != sample.binStep {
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
					code := ""
					if entry.Pool.V2 != nil {
						code = entry.Pool.V2.CodeSHA256
					}
					if entry.Pool.Stable != nil {
						code = entry.Pool.Stable.CodeSHA256
						if entry.Pool.Stable.Implementation != sample.deployment.PoolImplementation ||
							entry.Pool.Stable.ImplementationCodeSHA256 != sample.deployment.PoolImplementationCodeSHA256 {
							t.Fatal("pool implementation changed")
						}
					}
					if entry.TemplateBinding != nil {
						code = entry.TemplateBinding.ActualRuntimeSHA256
					}
					if entry.Pool.Lfj != nil {
						code = entry.Pool.Lfj.CodeSHA256
						if entry.Pool.Lfj.BinStep != sample.binStep || entry.Pool.Lfj.Implementation != sample.deployment.PoolImplementation ||
							entry.Pool.Lfj.ImplementationCodeSHA256 != sample.deployment.PoolImplementationCodeSHA256 {
							t.Fatal("LFJ clone implementation or bin step changed")
						}
					}
					if entry.Admission.Candidate != candidate || entry.Admission.StateDigest == "" || code == "" {
						t.Fatal("missing candidate, state, or code binding")
					}
					if sample.poolCodeSHA256 != "" && code != sample.poolCodeSHA256 {
						t.Fatalf("runtime code digest = %s, want %s", code, sample.poolCodeSHA256)
					}
					if sample.poolProtocol != "" && entry.Pool.Protocol != sample.poolProtocol ||
						sample.deployment.PoolCodeSHA256 != "" && code != sample.deployment.PoolCodeSHA256 {
						t.Fatalf("pool model or clone digest differs: %s %s", entry.Pool.Protocol, code)
					}
					binding := [3]string{candidate.ID, entry.Admission.StateDigest, code}
					if firstAdmission == ([3]string{}) {
						firstAdmission = binding
					} else if binding != firstAdmission {
						t.Fatalf("provider admission differs: %v, want %v", binding, firstAdmission)
					}
					if err := runtime.Close(); err != nil {
						t.Fatal(err)
					}
					if restartDelay > 0 {
						select {
						case <-time.After(restartDelay):
						case <-ctx.Done():
							t.Fatal(ctx.Err())
						}
						if err := providers.Refresh(ctx); err != nil {
							t.Fatal(err)
						}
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
					t.Logf("pool=%s state=%s runtime=%s raw=%s", sample.pool, binding[1], binding[2], candidate.Raw.Digest)
					if liquid := sample.liquidity; liquid != nil {
						later := ingest.CatalogAnchor{Chain: chain, Height: liquid.height, Hash: liquid.hash, Generation: 2}
						laterFence := fence
						laterFence.Generation = later.Generation
						start := time.Now()
						if err := restored.Revalidate(ctx, later, laterFence); err != nil {
							t.Fatalf("revalidate after liquidity indexed=%t elapsed=%s: %v", sample.deployment.Lfj.BinReadTree, time.Since(start), err)
						}
						elapsed := time.Since(start)
						next := restored.CatalogSnapshot(namespace)
						if !next.Ready || next.Anchor != later || next.Fence != laterFence || len(next.Entries) != 1 {
							t.Fatal("liquid pool missing from current catalog:", next.LastError)
						}
						entry := next.Entries[0]
						state := entry.Pool.Lfj
						if entry.Admission.Candidate != candidate || entry.Admission.At != later ||
							entry.Admission.StateDigest == binding[1] || state == nil || state.BlockHash != later.Hash ||
							len(state.Bins) == 0 {
							t.Fatal("liquid admission failed to refresh at the current anchor")
						}
						rawReserves := [2]domain.Amount{state.RawReserve0, state.RawReserve1}
						protocolFees := [2]domain.Amount{state.ProtocolFees0, state.ProtocolFees1}
						for i, reserve := range rawReserves {
							net := reserve.Big()
							net.Sub(net, protocolFees[i].Big())
							if net.String() != string(liquid.reserves[i]) {
								t.Fatalf("liquid token %d reserve = %s, want %s after fees", i, net, liquid.reserves[i])
							}
						}
						digest := entry.Admission.StateDigest
						if len(state.Bins) != liquid.bins || digest != liquid.digest {
							t.Fatalf("liquid bins=%d state=%s, want bins=%d state=%s", len(state.Bins), digest, liquid.bins, liquid.digest)
						}
						if firstLiquidityDigest == "" {
							firstLiquidityDigest = digest
						} else if digest != firstLiquidityDigest {
							t.Fatalf("liquid state digest = %s, want %s", digest, firstLiquidityDigest)
						}
						t.Logf("liquid pool=%s block=%d bins=%d state=%s indexed=%t elapsed=%s", sample.pool, liquid.height, len(state.Bins), digest, sample.deployment.Lfj.BinReadTree, elapsed)
					}
					validated++
				})
			}
			if !t.Failed() && validated != len(sources) {
				t.Skip("filtered RPC diagnostic only, missing dual-source validation")
			}
			completed++
		})
	}
	if !t.Failed() && completed != len(samples) {
		t.Skip("filtered factory diagnostic only, missing full sample coverage")
	}
}

func recordPublicLfjRPC(t *testing.T, client *rpc.Client, blockHash string) {
	t.Helper()
	path := os.Getenv("XONE_LFJ_RPC_CAPTURE")
	if path == "" {
		return
	}
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		if err := file.Close(); err != nil {
			t.Error(err)
		}
	})
	var mu sync.Mutex
	encoder := json.NewEncoder(file)
	client.SetHTTPRecorder(func(_ context.Context, _ string, method string, params json.RawMessage, response []byte, status int) error {
		if status != 200 || (method != "eth_call" && method != "eth_getCode" && method != "eth_getStorageAt") {
			return nil
		}
		var args []json.RawMessage
		var anchor struct {
			BlockHash        string `json:"blockHash"`
			RequireCanonical bool   `json:"requireCanonical"`
		}
		var reply struct {
			Result string `json:"result"`
		}
		if json.Unmarshal(params, &args) != nil || len(args) == 0 ||
			json.Unmarshal(args[len(args)-1], &anchor) != nil || anchor.BlockHash != blockHash || !anchor.RequireCanonical ||
			json.Unmarshal(response, &reply) != nil || reply.Result == "" {
			return nil
		}
		mu.Lock()
		defer mu.Unlock()
		return encoder.Encode(struct {
			Method string          `json:"method"`
			Params json.RawMessage `json:"params"`
			Result string          `json:"result"`
		}{method, params, reply.Result})
	})
}

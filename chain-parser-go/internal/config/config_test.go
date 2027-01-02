package config

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/domain"
)

func TestValidSingleFileAndInvalidYAML(t *testing.T) {
	s, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	if s.Config.Startup.Mode != "HEAD_FIRST" || s.PublicHash == "" {
		t.Fatal(s)
	}
	for _, raw := range []string{"a: 1\na: 2\n", "a: &x [1]\nb: *x\n", "a: ${HOME}\n"} {
		if _, e = decodeDocument([]byte(raw)); e == nil {
			t.Fatalf("accepted %s", raw)
		}
	}
}
func TestQuoteBudgetEconomicIdentity(t *testing.T) {
	path := filepath.Join(t.TempDir(), "config.yaml")
	cfg := solanaProfileRouterConfig(t).Config
	load := func() *Snapshot {
		t.Helper()
		raw, err := json.Marshal(cfg)
		if err != nil {
			t.Fatal(err)
		}
		if err = os.WriteFile(path, raw, 0600); err != nil {
			t.Fatal(err)
		}
		s, err := Load(path, "dex-router")
		if err != nil {
			t.Fatal(err)
		}
		return s
	}
	base := load()
	cfg.API.RPM++
	admission := load()
	if base.PublicHash == admission.PublicHash || base.EconomicHash != admission.EconomicHash {
		t.Fatal("request rate must affect only public identity")
	}
	cfg.API.QuoteQueueCapacity = 32
	cfg.API.QuoteQueueWaitMS = 500
	queued := load()
	if queued.PublicHash == admission.PublicHash || queued.EconomicHash != admission.EconomicHash {
		t.Fatal("queue settings must affect only public identity")
	}
	cfg.API.QuoteQueueCapacity, cfg.API.QuoteQueueWaitMS = 0, 0
	cfg.API.QuoteRefreshConcurrency = 4
	refreshed := load()
	if refreshed.PublicHash == admission.PublicHash || refreshed.EconomicHash != admission.EconomicHash {
		t.Fatal("refresh concurrency must affect only public identity")
	}
	cfg.API.QuoteRefreshConcurrency = 0
	cfg.API.QuoteTimeoutMS++
	if load().EconomicHash == admission.EconomicHash {
		t.Fatal("quote timeout missing from economic identity")
	}
	cfg.API.QuoteTimeoutMS = 0
	if cfg.Validate("dex-router") == nil {
		t.Fatal("accepted zero quote timeout")
	}
}

func TestQuoteQueueLimits(t *testing.T) {
	cfg := solanaProfileRouterConfig(t).Config
	raw, err := json.Marshal(cfg.API)
	if err != nil || strings.Contains(string(raw), "quote_queue_") {
		t.Fatal("default queue settings must be omitted", err)
	}
	cfg.API.QuoteTimeoutMS = 1001
	for _, tc := range []struct {
		capacity, wait uint64
		valid          bool
	}{
		{0, 0, true}, {1, 0, false}, {0, 1, false}, {1, 1, true},
		{1024, 500, true}, {1025, 500, false}, {1, 501, false},
	} {
		cfg.API.QuoteQueueCapacity, cfg.API.QuoteQueueWaitMS = tc.capacity, tc.wait
		if err := cfg.Validate("dex-router"); (err == nil) != tc.valid {
			t.Fatalf("queue settings %+v: %v", tc, err)
		}
	}
}

func TestQuoteRefreshConcurrencyLimit(t *testing.T) {
	cfg := solanaProfileRouterConfig(t).Config
	cfg.API.QuoteRefreshConcurrency = uint64(cfg.API.QuoteConcurrency)
	if err := cfg.Validate("dex-router"); err != nil {
		t.Fatal("rejected refresh concurrency at the limit", err)
	}
	cfg.API.QuoteRefreshConcurrency++
	if cfg.Validate("dex-router") == nil {
		t.Fatal("accepted refresh concurrency above the limit")
	}
	cfg.API.QuoteConcurrency = -1
	if cfg.Validate("dex-router") == nil {
		t.Fatal("accepted negative quote concurrency")
	}
}

func TestQuoteRefreshConcurrencyIsRouterOnly(t *testing.T) {
	const fixture = "../../config/config-test.yaml"
	s, err := Load(fixture, "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	encoded, err := json.Marshal(s.Config.API)
	if err != nil || s.Config.API.QuoteRefreshConcurrency != 0 || strings.Contains(string(encoded), "quote_refresh_concurrency") {
		t.Fatal("refresh concurrency must default to zero and be omitted", err)
	}
	s.Config.API.QuoteRefreshConcurrency = 4
	if s.Config.Validate("chain-parser-go") == nil {
		t.Fatal("accepted refresh concurrency in parser config")
	}

	raw, err := os.ReadFile(fixture)
	if err != nil {
		t.Fatal(err)
	}
	doc, err := decodeDocument(raw)
	if err != nil {
		t.Fatal(err)
	}
	api := doc["api"].(map[string]any)
	path := filepath.Join(t.TempDir(), "config.json")
	for _, key := range []string{"quote_refresh_concurrency", "Quote_Refresh_Concurrency"} {
		for _, value := range []any{4, 0, nil} {
			api[key] = value
			data, err := json.Marshal(doc)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(path, data, 0600); err != nil {
				t.Fatal(err)
			}
			if _, err := Load(path, "chain-parser-go"); err == nil || err.Error() != "CONFIG_SCHEMA_MISMATCH" {
				t.Fatalf("%s=%v: expected schema mismatch, got %v", key, value, err)
			}
		}
		delete(api, key)
	}
}

func TestTraceSampleEvery(t *testing.T) {
	raw, err := os.ReadFile("../../config/config-test.yaml")
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "sampling.yaml")
	load := func(extra string) (*Snapshot, error) {
		t.Helper()
		data := strings.Replace(string(raw), `"logging": {`, `"logging": {`+extra, 1)
		if err := os.WriteFile(path, []byte(data), 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "chain-parser-go")
	}
	for extra, want := range map[string]uint64{"": 100, `"trace_sample_every":1,`: 1, `"trace_sample_every":1000000,`: 1000000} {
		s, err := load(extra)
		if err != nil || s.Config.Logging.TraceInterval() != want {
			t.Fatal(extra, err)
		}
		encoded, err := json.Marshal(s.Config.Logging)
		if err != nil || strings.Contains(string(encoded), "trace_sample_every") != (extra != "") {
			t.Fatal("sampling field presence changed", extra, err)
		}
	}
	for _, bad := range []string{"0", "-1", "1000001", "1.0", "null", "true", `"1"`, `1,"TRACE_SAMPLE_EVERY":2`} {
		if _, err := load(`"trace_sample_every":` + bad + ","); err == nil {
			t.Fatal("accepted", bad)
		}
	}
}

func TestChainMaxStateAgeMS(t *testing.T) {
	const fixture = "../../config/config-test.yaml"
	original, err := Load(fixture, "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(fixture)
	if err != nil {
		t.Fatal(err)
	}
	doc, err := decodeDocument(raw)
	if err != nil {
		t.Fatal(err)
	}
	chain := doc["chains"].([]any)[0].(map[string]any)
	path := filepath.Join(t.TempDir(), "age.yaml")
	load := func() (*Snapshot, error) {
		t.Helper()
		data, err := json.Marshal(doc)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, data, 0600); err != nil {
			t.Fatal(err)
		}
		return Load(path, "chain-parser-go")
	}
	key := original.Config.Chains[0].Key
	if original.Config.MaxBaselineAgeMS(key) != original.Config.Startup.MaxAge {
		t.Fatal("missing per-chain age changed the global limit")
	}
	for _, alias := range []string{"MAX_STATE_AGE_MS", "max_State_age_ms"} {
		for _, value := range []any{nil, 1000} {
			chain[alias] = value
			if _, err := load(); err == nil || err.Error() != "CHAIN_MAX_STATE_AGE_INVALID" {
				t.Fatalf("accepted noncanonical %s=%v: %v", alias, value, err)
			}
			chain["max_state_age_ms"] = 500
			if _, err := load(); err == nil || err.Error() != "CHAIN_MAX_STATE_AGE_INVALID" {
				t.Fatalf("accepted duplicate %s=%v: %v", alias, value, err)
			}
			delete(chain, "max_state_age_ms")
			delete(chain, alias)
		}
	}
	doc["CHAINS"] = doc["chains"]
	if _, err := load(); err == nil || err.Error() != "CONFIG_CHAINS_TYPE" {
		t.Fatal("accepted duplicate chain list", err)
	}
	delete(doc, "CHAINS")
	chain["max_state_age_mss"] = 500
	if _, err := load(); err == nil || err.Error() != "CONFIG_SCHEMA_MISMATCH" {
		t.Fatal("accepted misspelled age field", err)
	}
	delete(chain, "max_state_age_mss")
	for _, invalid := range []any{nil, 0, uint64(315360000001)} {
		chain["max_state_age_ms"] = invalid
		if _, err := load(); err == nil || err.Error() != "CHAIN_MAX_STATE_AGE_INVALID" {
			t.Fatalf("invalid age %v: %v", invalid, err)
		}
	}
	for _, age := range []uint64{1, 315360000000} {
		chain["max_state_age_ms"] = age
		s, err := load()
		if err != nil {
			t.Fatal(err)
		}
		if s.PublicHash == original.PublicHash || s.EconomicHash == original.EconomicHash {
			t.Fatal("chain age absent from configuration hashes")
		}
		s.Config.Startup.MaxAge = 60000
		if got := s.Config.MaxBaselineAgeMS(key); got != min(age, uint64(60000)) {
			t.Fatalf("chain age %d produced %d", age, got)
		}
	}
	delete(chain, "max_state_age_ms")
	if s, err := load(); err != nil || s.PublicHash != original.PublicHash || s.EconomicHash != original.EconomicHash {
		t.Fatal("omitting chain age changed config identity", err)
	}
}

func TestInvalidConfigDoesNotLeakSecrets(t *testing.T) {
	dir := t.TempDir()
	p := filepath.Join(dir, "bad.yaml")
	os.WriteFile(p, []byte("secret: do-not-print-this\n"), 0600)
	_, e := Load(p, "chain-parser-go")
	if e == nil || strings.Contains(e.Error(), "do-not-print-this") {
		t.Fatal(e)
	}
}

func TestEVMHistoryRPCRejectsOverlappingSources(t *testing.T) {
	loaded, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg := loaded.Config
	chain := &cfg.Chains[0]
	chain.RPCURLs = []string{"https://online.example.invalid/primary"}
	primary := "https://archive-one.example.invalid/rpc"
	witness := "https://archive-two.example.invalid/rpc"
	for _, tc := range []struct {
		name      string
		endpoints map[string][]string
		valid     bool
	}{
		{"unconfigured", nil, true},
		{"dedicated", map[string][]string{chain.Key: {primary, witness}}, true},
		{"one source", map[string][]string{chain.Key: {primary}}, false},
		{"wrong chain", map[string][]string{"evm:1": {primary, witness}}, false},
		{"online alias", map[string][]string{chain.Key: {primary, "https://ONLINE.example.invalid.:0443/other"}}, false},
		{"history alias", map[string][]string{chain.Key: {primary, "https://archive-one.example.invalid:443/witness"}}, false},
		{"malformed endpoint", map[string][]string{chain.Key: {primary, "ftp://archive-two.example.invalid"}}, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			cfg.History.EVMRPCURLs = tc.endpoints
			err := cfg.Validate("chain-parser-go")
			if tc.valid && err != nil || !tc.valid && (err == nil || err.Error() != "CONFIG_EVM_HISTORY_RPC_URLS") {
				t.Fatal(err)
			}
		})
	}
}
func TestConfigUnderSymlinkDirectory(t *testing.T) {
	root, e := filepath.Abs("../../config")
	if e != nil {
		t.Fatal(e)
	}
	link := filepath.Join(t.TempDir(), "bundle")
	if e = os.Symlink(root, link); e != nil {
		t.Fatal(e)
	}
	if _, e = Load(filepath.Join(link, "config-test.yaml"), "chain-parser-go"); e != nil {
		t.Fatal(e)
	}
}
func TestOversizedDurationRejectedBeforeOpeningDependencies(t *testing.T) {
	s, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	s.Config.Control.LeaseTTLMS = ^uint64(0)
	if s.Config.Validate("chain-parser-go") == nil {
		t.Fatal("oversized lease accepted")
	}
}

func TestJournalAnalyticsModeIsExplicitAndCannotOwnLease(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.Service.Mode = "journal"
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("online service accepted journal-only mode")
	}
	cfg.Config.Service.Role = "analytics"
	cfg.Config.Chains[0].AnalysisIntervalMS = 60000
	cfg.Config.Journal.Transport = "kafka"
	cfg.Config.Journal.Kafka.Brokers = []string{"127.0.0.1:9092"}
	cfg.Config.Journal.Kafka.Topics = map[string]string{"evm:31337": "canonical.evm"}
	if e = cfg.Config.Validate("chain-parser-go"); e != nil {
		t.Fatal(e)
	}
	cfg.Config.Control.Backend = "postgres"
	cfg.Config.Control.DSNFile = "secrets/dsn"
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("analytics journal job allowed control lease backend")
	}
}

func TestKafkaTLSProfilesFailClosed(t *testing.T) {
	s, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	if profile, err := s.KafkaTLS(); err != nil || profile != nil {
		t.Fatalf("explicit development profile: %v", err)
	}
	s.Config.Journal.Kafka.TLSCAFile = "ca.pem"
	if err := s.Config.Validate("chain-parser-go"); err == nil {
		t.Fatal("plaintext accepted TLS materials")
	}
	k := &s.Config.Journal.Kafka
	k.SecurityProtocol = "SSL"
	k.TLSCertFile = "client.pem"
	k.TLSKeyFile = "client.key"
	if err := s.Config.Validate("chain-parser-go"); err == nil {
		t.Fatal("TLS accepted development plaintext flag")
	}
	k.AllowPlaintext = false
	if err := s.Config.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	if _, err := s.KafkaTLS(); err == nil || err.Error() != "MTLS_CA_FILE" {
		t.Fatalf("missing CA file accepted: %v", err)
	}
	k.TLSKeyFile = ""
	if err := s.Config.Validate("chain-parser-go"); err == nil {
		t.Fatal("TLS accepted incomplete credentials")
	}
}

func TestV3RequiresExplicitCodeAndFiniteTickBudget(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	p := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: "uniswap-v3", Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: 3000, FeeDenominator: 1000000}
	cfg.Config.Chains[0].Pools = []PoolConfig{p}
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("V3 without code/proof budget accepted")
	}
	p.V3 = &V3PoolConfig{ExpectedFactory: "0x" + strings.Repeat("4", 40), ExpectedCodeSHA256: strings.Repeat("a", 64), TickWordRadius: 1, MaxInitializedTicks: 1024, MaxSteps: 512}
	cfg.Config.Chains[0].Pools[0] = p
	if e = cfg.Config.Validate("chain-parser-go"); e != nil {
		t.Fatal(e)
	}
	cfg.Config.Chains[0].Pools[0].V3.TickReadConcurrency = 5
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("unbounded tick concurrency accepted")
	}
	cfg.Config.Chains[0].Pools[0].V3.TickReadConcurrency = 4
	cfg.Config.Chains[0].Pools[0].V3.TickReadBatchSize = 17
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("unbounded tick batch accepted")
	}
	cfg.Config.Chains[0].Pools[0].V3.TickReadBatchSize = 16
	if err := cfg.Config.Validate("chain-parser-go"); err != nil {
		t.Fatal(err)
	}
	cfg.Config.Chains[0].Pools[0].V3.TickWordRadius = 17
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("unbounded tick radius accepted")
	}
}

func TestSingleFileWithoutDevelopmentCredentials(t *testing.T) {
	raw, err := os.ReadFile("../../config/config-test.yaml")
	if err != nil {
		t.Fatal(err)
	}
	doc, err := decodeDocument(raw)
	if err != nil {
		t.Fatal(err)
	}
	doc["service"].(map[string]any)["mode"] = "rpc"
	api := doc["api"].(map[string]any)
	delete(api, "auth_token")
	delete(api, "quote_timeout_ms")
	delete(api, "quote_concurrency")
	delete(doc, "routing")
	delete(doc, "simulation")
	for _, value := range doc["chains"].([]any) {
		ch := value.(map[string]any)
		delete(ch, "fixture_path")
		ch["rpc_urls"] = []string{"http://127.0.0.1:8545"}
	}
	path := filepath.Join(t.TempDir(), "config-dev.yaml")
	write := func() {
		raw, err := json.Marshal(doc)
		if err != nil {
			t.Fatal(err)
		}
		if err = os.WriteFile(path, raw, 0600); err != nil {
			t.Fatal(err)
		}
	}
	write()
	cfg, err := Load(path, "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	if cfg.Token != "" {
		t.Fatal("unexpected development credential")
	}
	doc["service"].(map[string]any)["mode"] = "fixture"
	write()
	if _, err = Load(path, "chain-parser-go"); err == nil {
		t.Fatal("production entry accepted fixture mode")
	}
}

func TestRemovedManifestAndFixtureFieldsAreRejected(t *testing.T) {
	raw, e := os.ReadFile("../../config/config-test.yaml")
	if e != nil {
		t.Fatal(e)
	}
	var base map[string]any
	if e = json.Unmarshal(raw, &base); e != nil {
		t.Fatal(e)
	}
	path := filepath.Join(t.TempDir(), "config-test.yaml")
	cases := []map[string]any{{"schema_version": 1, "release_id": "old", "files": []any{}}}
	var withFixture map[string]any
	_ = json.Unmarshal(raw, &withFixture)
	withFixture["chains"].([]any)[0].(map[string]any)["fixture_path"] = "sample.json"
	cases = append(cases, withFixture)
	for _, doc := range cases {
		b, e := json.Marshal(doc)
		if e != nil {
			t.Fatal(e)
		}
		if e = os.WriteFile(path, b, 0600); e != nil {
			t.Fatal(e)
		}
		if _, e = Load(path, "chain-parser-go"); e == nil {
			t.Fatal("removed config format was accepted")
		}
	}
}

func TestAPIAuthDoesNotChangePublicBusinessFingerprint(t *testing.T) {
	raw, e := os.ReadFile("../../config/config-test.yaml")
	if e != nil {
		t.Fatal(e)
	}
	var doc map[string]any
	_ = json.Unmarshal(raw, &doc)
	path := filepath.Join(t.TempDir(), "config-test.yaml")
	write := func() {
		b, e := json.Marshal(doc)
		if e != nil {
			t.Fatal(e)
		}
		if e = os.WriteFile(path, b, 0600); e != nil {
			t.Fatal(e)
		}
	}
	write()
	without, e := Load(path, "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	doc["api"].(map[string]any)["auth_token"] = "explicit-business-api-token-123456"
	doc["journal"].(map[string]any)["source_auth_tokens"] = map[string]string{"http://127.0.0.1:8091": "upstream-only-token-1234567890"}
	write()
	with, e := Load(path, "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	if without.PublicHash != with.PublicHash || without.EconomicHash != with.EconomicHash {
		t.Fatal("authentication leaked into a public business fingerprint")
	}
	if with.Token != "explicit-business-api-token-123456" {
		t.Fatal("explicit auth token was not loaded")
	}
}

func TestCredentialKeyCaseCannotAffectPublicFingerprint(t *testing.T) {
	raw, e := os.ReadFile("../../config/config-test.yaml")
	if e != nil {
		t.Fatal(e)
	}
	var doc map[string]any
	_ = json.Unmarshal(raw, &doc)
	path := filepath.Join(t.TempDir(), "config-test.yaml")
	write := func() {
		b, e := json.Marshal(doc)
		if e != nil {
			t.Fatal(e)
		}
		if e = os.WriteFile(path, b, 0600); e != nil {
			t.Fatal(e)
		}
	}
	write()
	baseline, e := Load(path, "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	for _, token := range []string{"upstream-only-token-1234567890", "rotated-upstream-token-1234567"} {
		doc["journal"].(map[string]any)["SOURCE_AUTH_TOKENS"] = map[string]string{"http://127.0.0.1:8091": token}
		doc["API"] = map[string]any{"AUTH_TOKEN": token}
		write()
		cfg, e := Load(path, "chain-parser-go")
		if e != nil {
			t.Fatal(e)
		}
		if cfg.PublicHash != baseline.PublicHash {
			t.Fatal("case variant of an authentication field affected the public fingerprint")
		}
	}
}

func TestNamedDexVersionsRequireCorrectIdentityAndFee(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	for _, name := range []string{"pancake-v1", "pancake-v2", "sushiswap-v2"} {
		profile, _ := domain.Protocol(name)
		p := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: name, Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: profile.FeeNumerator, FeeDenominator: profile.FeeDenominator}
		cfg.Config.Chains[0].Pools = []PoolConfig{p}
		if cfg.Config.Validate("chain-parser-go") == nil {
			t.Fatal("named DEX without identity accepted")
		}
		p.V2 = &V2PoolConfig{ExpectedFactory: "0x" + strings.Repeat("4", 40), ExpectedCodeSHA256: strings.Repeat("a", 64)}
		cfg.Config.Chains[0].Pools[0] = p
		if e = cfg.Config.Validate("chain-parser-go"); e != nil {
			t.Fatal(name, e)
		}
		cfg.Config.Chains[0].Pools[0].FeeNumerator++
		if cfg.Config.Validate("chain-parser-go") == nil {
			t.Fatal("wrong fee accepted")
		}
	}
}

func TestStableProfilesRequireExplicitModelIdentity(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	p := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: "aerodrome-v2-stable", Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeDenominator: 10000}
	cfg.Config.Chains[0].Pools = []PoolConfig{p}
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("unidentified stable model accepted")
	}
	p.Stable = &StablePoolConfig{ExpectedCodeSHA256: strings.Repeat("a", 64), ExpectedFactory: "0x" + strings.Repeat("4", 40), ExpectedFactoryCodeSHA256: strings.Repeat("b", 64)}
	cfg.Config.Chains[0].Pools[0] = p
	if e = cfg.Config.Validate("chain-parser-go"); e != nil {
		t.Fatal(e)
	}
}

func TestV3OptionalFactoryDigestValidatedForEveryProfile(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	for _, name := range []string{"uniswap-v3", "pancake-v3"} {
		p := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: name, Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeNumerator: 3000, FeeDenominator: 1000000, V3: &V3PoolConfig{ExpectedFactory: "0x" + strings.Repeat("4", 40), ExpectedCodeSHA256: strings.Repeat("a", 64), TickWordRadius: 1, MaxInitializedTicks: 32, MaxSteps: 512}}
		for _, hash := range []string{"", strings.Repeat("b", 64), "aa", strings.Repeat("g", 64), strings.Repeat("B", 64)} {
			p.V3.ExpectedFactoryCodeSHA256 = hash
			cfg.Config.Chains[0].Pools = []PoolConfig{p}
			e = cfg.Config.Validate("chain-parser-go")
			if (hash == "" || hash == strings.Repeat("b", 64)) != (e == nil) {
				t.Fatalf("%s digest %q: %v", name, hash, e)
			}
		}
	}
}

func TestVelodromeProfilesRequirePinnedFactoryAndImplementationIdentity(t *testing.T) {
	for _, name := range []string{"velodrome-v2-stable", "velodrome-v2-volatile"} {
		cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
		if e != nil {
			t.Fatal(e)
		}
		p := PoolConfig{ID: "0x" + strings.Repeat("3", 40), Protocol: name, Token0: "0x" + strings.Repeat("1", 40), Token1: "0x" + strings.Repeat("2", 40), FeeDenominator: 10000}
		cfg.Config.Chains[0].Pools = []PoolConfig{p}
		if cfg.Config.Validate("chain-parser-go") == nil {
			t.Fatal("unidentified Velodrome model accepted")
		}
		p.Stable = &StablePoolConfig{ExpectedCodeSHA256: strings.Repeat("a", 64), ExpectedFactory: "0x" + strings.Repeat("4", 40), ExpectedFactoryCodeSHA256: strings.Repeat("b", 64)}
		cfg.Config.Chains[0].Pools[0] = p
		if e = cfg.Config.Validate("chain-parser-go"); e != nil {
			t.Fatal(e)
		}
		p.Stable.ExpectedFactoryCodeSHA256 = ""
		if cfg.Config.Validate("chain-parser-go") == nil {
			t.Fatal("unbound Velodrome factory accepted")
		}
	}
}

func TestCORSOriginsAreBoundedAndRejectCredentialsAndPaths(t *testing.T) {
	s, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	for _, origin := range []string{"http://127.0.0.1:5173", "https://quotes.example.com"} {
		s.Config.API.CORSAllowedOrigins = []string{origin}
		if e = s.Config.Validate("chain-parser-go"); e != nil {
			t.Fatal(e)
		}
	}
	for _, origin := range []string{"*", "null", "https://example.com/path", "http://user:pass@example.com", "https://example.com?token=a", "https://a\r\nb", "file://localhost"} {
		s.Config.API.CORSAllowedOrigins = []string{origin}
		if s.Config.Validate("chain-parser-go") == nil {
			t.Fatal("accepted", origin)
		}
	}
}

func TestSolanaPriorityFeeIsOptionalAndCannotRunInsideParser(t *testing.T) {
	s, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(s.Config.Simulation)
	if err != nil || strings.Contains(string(raw), "solana_compute_unit_price_micro_lamports") {
		t.Fatal("zero compute price must retain canonical config", err)
	}
	s.Config.Simulation.SolanaComputeUnitPriceMicroLamports = 1
	if s.Config.Validate("chain-parser-go") == nil {
		t.Fatal("parser accepted a Solana compute unit price")
	}
}

func TestSolanaRuntimeManifestCannotRunInsideParser(t *testing.T) {
	s, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(s.Config.API)
	if err != nil || strings.Contains(string(raw), "solana_runtime_manifest") {
		t.Fatal("empty manifest must retain canonical config", err)
	}
	for _, path := range []string{"/tmp/sbf.json", "x\x00bad", strings.Repeat("a", 4097)} {
		c := s.Config
		c.API.SolanaRuntimeManifest = path
		if c.Validate("chain-parser-go") == nil {
			t.Fatal("parser accepted execution runtime", path)
		}
	}
}

func TestWalletSubmissionCannotBeEnabledInParser(t *testing.T) {
	s, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	raw, err := json.Marshal(s.Config.API)
	if err != nil || strings.Contains(string(raw), "transaction_submission_enabled") {
		t.Fatal("submission must be absent by default", err)
	}
	for _, which := range []string{"enabled", "journal", "chains", "pending"} {
		c := s.Config
		switch which {
		case "enabled":
			c.API.TransactionSubmissionEnabled = true
		case "journal":
			c.API.TransactionReceiptJournal = "receipts.ndjson"
		case "chains":
			c.API.TransactionSubmissionChains = []string{"solana:mainnet-beta"}
		case "pending":
			c.API.TransactionMaxPending = 1
		}
		if c.Validate("chain-parser-go") == nil {
			t.Fatal("parser accepted wallet policy", which)
		}
	}
}

func TestContinuousJournalAnalyticsCannotRunAsOnlineOrAcquireALease(t *testing.T) {
	cfg, e := Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.Service.Mode = "journal-continuous"
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("online continuous worker admitted")
	}
	cfg.Config.Service.Role = "analytics"
	cfg.Config.Chains[0].AnalysisIntervalMS = 60000
	cfg.Config.Journal.Transport = "kafka"
	cfg.Config.Journal.Kafka.Brokers = []string{"127.0.0.1:9092"}
	cfg.Config.Journal.Kafka.Topics = map[string]string{"evm:31337": "canonical.evm"}
	if e = cfg.Config.Validate("chain-parser-go"); e != nil {
		t.Fatal(e)
	}
	cfg.Config.Control.Backend = "postgres"
	cfg.Config.Control.DSNFile = "secrets/dsn"
	if cfg.Config.Validate("chain-parser-go") == nil {
		t.Fatal("continuous analytics lease admitted")
	}
}

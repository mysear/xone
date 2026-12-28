package config

import (
	"encoding/json"
	"os"
	"strings"
	"testing"
)

type independentSourceCase struct {
	Name        string               `json:"name"`
	RPCURLs     []string             `json:"rpc_urls"`
	RPCSources  *[]RPCSourceIdentity `json:"rpc_sources"`
	Yellowstone json.RawMessage      `json:"yellowstone"`
	Require     bool                 `json:"require_independent_sources"`
	Expected    *string              `json:"expected_error"`
	GoSupported bool                 `json:"go_supported"`
}

func TestSharedIndependentSourceVectors(t *testing.T) {
	b, err := os.ReadFile("testdata/independent-sources.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []independentSourceCase
	if err := json.Unmarshal(b, &cases); err != nil {
		t.Fatal(err)
	}
	if len(cases) < 30 {
		t.Fatalf("only %d cases", len(cases))
	}
	for _, tc := range cases {
		if !tc.GoSupported {
			continue
		}
		got := validateRPCSourceSet(tc.RPCURLs, tc.RPCSources, tc.Require)
		if tc.Expected == nil {
			if got != nil {
				t.Errorf("%s: unexpected %v", tc.Name, got)
			}
		} else if got == nil || got.Error() != *tc.Expected {
			t.Errorf("%s: got %v, want %s", tc.Name, got, *tc.Expected)
		}
	}
}

func TestIndependentSourcePairEnumeration(t *testing.T) {
	b, err := os.ReadFile("testdata/independent-sources.json")
	if err != nil {
		t.Fatal(err)
	}
	var cases []independentSourceCase
	if err := json.Unmarshal(b, &cases); err != nil {
		t.Fatal(err)
	}
	for _, tc := range cases {
		if !tc.Require || tc.Expected != nil || tc.RPCSources == nil {
			continue
		}
		sources := *tc.RPCSources
		found := false
		for i := range sources {
			for j := i + 1; j < len(sources); j++ {
				if sources[i].Provider != sources[j].Provider && sources[i].FailureDomain != sources[j].FailureDomain {
					found = true
				}
			}
		}
		if !found {
			t.Errorf("%s has no independent pair", tc.Name)
		}
	}
}

func TestIndependentSourcesFixedSeedRandom2000(t *testing.T) {
	seed := uint64(0x9e3779b97f4a7c15)
	next := func() uint64 { seed ^= seed << 7; seed ^= seed >> 9; return seed }
	for n := 0; n < 2000; n++ {
		count := int(next()%6) + 1
		urls := make([]string, count)
		sources := make([]RPCSourceIdentity, count)
		for i := range urls {
			urls[i] = "https://random-" + string(rune('a'+i)) + ".example"
			sources[i] = RPCSourceIdentity{Provider: string(rune('a' + next()%3)), FailureDomain: string(rune('x' + next()%3))}
		}
		expected := false
		for i := range sources {
			for j := i + 1; j < len(sources); j++ {
				if sources[i].Provider != sources[j].Provider && sources[i].FailureDomain != sources[j].FailureDomain {
					expected = true
				}
			}
		}
		got := validateRPCSourceSet(urls, &sources, true) == nil
		if got != expected {
			t.Fatalf("seed case %d: got %v want %v", n, got, expected)
		}
		reversedURLs := append([]string(nil), urls...)
		reversedSources := append([]RPCSourceIdentity(nil), sources...)
		for i, j := 0, len(reversedURLs)-1; i < j; i, j = i+1, j-1 {
			reversedURLs[i], reversedURLs[j] = reversedURLs[j], reversedURLs[i]
			reversedSources[i], reversedSources[j] = reversedSources[j], reversedSources[i]
		}
		if (validateRPCSourceSet(reversedURLs, &reversedSources, true) == nil) != expected {
			t.Fatalf("seed case %d changed after source reorder", n)
		}
	}
}

func TestIndependentSourcesDoNotLeakURLs(t *testing.T) {
	url := "https://user:secret@bad host.example/path?token=secret"
	err := validateRPCSourceSet([]string{url, "https://b.example"}, &[]RPCSourceIdentity{{"a", "x"}, {"b", "y"}}, true)
	if err == nil || strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), url) {
		t.Fatalf("error leaked URL or secret: %v", err)
	}
}

func TestRequireIndependentSourcesStillRejectsEmptyChains(t *testing.T) {
	snapshot, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	snapshot.Config.Service.RequireIndependentSources = true
	snapshot.Config.Chains = nil
	if err := snapshot.Config.Validate("chain-parser-go"); err == nil || err.Error() != "CONFIG_CONSTRAINT_VIOLATION" {
		t.Fatalf("empty chains result: %v", err)
	}
}

func TestIndependentSourcesBothDimensionsAndHostGuards(t *testing.T) {
	if err := validateRPCSourceSet([]string{"https://a.example", "https://b.example"}, &[]RPCSourceIdentity{{"a", "x"}, {"b", "x"}}, true); err == nil {
		t.Fatal("same domain must fail")
	}
	if err := validateRPCSourceSet([]string{"https://a.example", "https://A.EXAMPLE.:2"}, &[]RPCSourceIdentity{{"a", "x"}, {"b", "y"}}, true); err == nil {
		t.Fatal("same host different provider must fail")
	}
}

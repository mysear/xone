package service

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"math/rand/v2"
	"net/http"
	"net/http/httptest"
	"reflect"
	"strings"
	"sync/atomic"
	"testing"
	"testing/synctest"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/reducer"
)

func BenchmarkChainReadinessFreshness(b *testing.B) {
	for _, n := range []int{16, 256, 1024} {
		b.Run(fmt.Sprint(n), func(b *testing.B) {
			s := &Service{cfg: &config.Snapshot{}}
			s.cfg.Config.Startup.MaxAge = 60000
			s.cfg.Config.Chains = make([]config.Chain, n)
			refs := make([]domain.SnapshotRef, n)
			for i := range refs {
				key := fmt.Sprintf("evm:%d", i+1)
				s.cfg.Config.Chains[i].Key = key
				refs[i].Block.ChainKey = key
				refs[i].Block.TimestampMS = uint64(time.Now().UnixMilli())
			}
			s.chainPositions = configuredChainPositions(s.cfg.Config.Chains)
			for b.Loop() {
				for i := range refs {
					if !s.currentReferenceFresh(refs[i]) {
						b.Fatal("unexpected stale reference")
					}
				}
			}
		})
	}
}

func TestChainReadinessIndexedAgeMatchesConfig(t *testing.T) {
	s := readinessService(t)
	cfg := &s.cfg.Config
	check := func() {
		t.Helper()
		for _, key := range []string{"evm:56", "evm:1"} {
			if got, want := s.maxBaselineAgeMS(key), cfg.MaxBaselineAgeMS(key); got != want {
				t.Fatalf("age limit for %s: got %d, want %d", key, got, want)
			}
		}
	}
	check()
	cfg.Chains[0].MaxStateAgeMS = new(cfg.Startup.MaxAge + 1)
	cfg.Chains[1].MaxStateAgeMS = new(cfg.Startup.MaxAge - 1)
	check()
	cfg.Chains[0], cfg.Chains[1] = cfg.Chains[1], cfg.Chains[0]
	check()
	s.chainPositions = nil
	check()
}

func readinessService(t *testing.T, timestamps ...uint64) *Service {
	t.Helper()
	cfg, err := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Token = "explicit-readiness-test-token"
	cfg.Config.Startup.MaxAge = 60000
	cfg.Config.Chains = []config.Chain{cfg.Config.Chains[0], cfg.Config.Chains[0]}
	cfg.Config.Chains[0].Key, cfg.Config.Chains[1].Key = "evm:56", "evm:1"
	source := testSnapshotSource(t)
	s, err := NewWithSource(cfg, source)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(s.Close)
	for i, ts := range timestamps {
		ch := cfg.Config.Chains[i]
		snapshot, err := source(context.Background(), ch)
		if err != nil {
			t.Fatal(err)
		}
		snapshot.Reference.Block.ChainKey = ch.Key
		snapshot.Reference.Block.TimestampMS = ts
		for j := range snapshot.Pools {
			snapshot.Pools[j].ChainKey = ch.Key
		}
		if err := s.stores[ch.Key].InstallBaseline(snapshot); err != nil {
			t.Fatal(err)
		}
	}
	return s
}

func checkReadiness(t *testing.T, h http.Handler, suffix string, status int, want string) {
	t.Helper()
	w := httptest.NewRecorder()
	h.ServeHTTP(w, httptest.NewRequest("GET", "/health/ready"+suffix, nil))
	var gotJSON, wantJSON any
	if err := json.Unmarshal([]byte(want), &wantJSON); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(w.Body.Bytes(), &gotJSON); err != nil || w.Code != status || !reflect.DeepEqual(gotJSON, wantJSON) {
		t.Fatalf("/health/ready%s got %d %s, want %d %s", suffix, w.Code, w.Body, status, want)
	}
}

func TestChainReadinessRoutes(t *testing.T) {
	s := readinessService(t, uint64(time.Now().UnixMilli()))
	h := s.Handler()
	const ready = `{"chainKey":"evm:56","ready":true,"reason":""}`
	const missing = `{"chainKey":"evm:1","ready":false,"reason":"NO_BASELINE"}`
	checkReadiness(t, h, "", 200, `{"ready":true,"scope":"PARSER_STATE_SCOPE"}`)
	checkReadiness(t, h, "/evm:56", 200, ready)
	checkReadiness(t, h, "/evm%3A56", 200, ready)
	checkReadiness(t, h, "/evm:1", 503, missing)
	checkReadiness(t, h, "/chains", 200, `{"chains":[`+ready+","+missing+`]}`)
	checkReadiness(t, h, "/evm:999", 404, `{"chainKey":"evm:999","ready":false,"reason":"UNKNOWN_CHAIN"}`)
	s.stores["evm:56"].Suspend()
	checkReadiness(t, h, "/evm:56", 503, `{"chainKey":"evm:56","ready":false,"reason":"STATE_UNAVAILABLE"}`)
	checkReadiness(t, h, "", 503, `{"ready":false,"scope":"PARSER_STATE_SCOPE"}`)
}

// Install real reducer baselines outside synctest so Pebble's background
// workers are independent of the virtual clock.
var readinessEpoch = uint64(time.Date(2000, 1, 1, 0, 0, 0, 0, time.UTC).UnixMilli())

func TestChainReadinessAgeBoundary(t *testing.T) {
	s := readinessService(t, readinessEpoch-1000, readinessEpoch+30001)
	s.cfg.Config.Chains[0].MaxStateAgeMS = new(uint64(1000))
	h := s.Handler()
	synctest.Test(t, func(t *testing.T) {
		checkReadiness(t, h, "/evm:56", 200, `{"chainKey":"evm:56","ready":true,"reason":""}`)
		checkReadiness(t, h, "/evm:1", 503, `{"chainKey":"evm:1","ready":false,"reason":"BASELINE_FUTURE_TIMESTAMP"}`)
		time.Sleep(time.Millisecond)
		checkReadiness(t, h, "/evm:56", 503, `{"chainKey":"evm:56","ready":false,"reason":"BASELINE_TOO_OLD"}`)
		checkReadiness(t, h, "/evm:1", 200, `{"chainKey":"evm:1","ready":true,"reason":""}`)
	})
}

func TestChainReadinessAuthorityAndMetrics(t *testing.T) {
	s := readinessService(t, uint64(time.Now().UnixMilli()))
	s.cfg.Config.Journal.Transport = "kafka"
	var calls atomic.Int32
	s.checkCommittedReference = func(context.Context, control.Lease, domain.SnapshotRef) error {
		calls.Add(1)
		return errors.New("sensitive authority details")
	}
	h := s.Handler()
	checkReadiness(t, h, "/evm:56", 503, `{"chainKey":"evm:56","ready":false,"reason":"WRITER_UNAVAILABLE"}`)
	w := httptest.NewRecorder()
	h.ServeHTTP(w, httptest.NewRequest("GET", "/metrics", nil))
	for _, sample := range []string{`xone_parser_chain_ready{chain="evm:56"} 1`, `xone_parser_chain_ready{chain="evm:1"} 0`} {
		if w.Code != 200 || !strings.Contains(w.Body.String(), sample+"\n") {
			t.Fatalf("missing %s, status %d", sample, w.Code)
		}
	}
	if calls.Load() != 1 {
		t.Fatalf("expected one authority check and none for metrics, got %d", calls.Load())
	}
}

type blockedMetricsHistory struct {
	HistorySink
	release chan struct{}
}

func (b blockedMetricsHistory) Status(context.Context) (reducer.HistoryQueueStatus, error) {
	<-b.release
	return reducer.HistoryQueueStatus{}, nil
}

func TestChainReadinessMetricsDeadline(t *testing.T) {
	s := readinessService(t)
	defer func() { s.historyRuntime = nil }()
	s.cfg.Config.Journal.TimeoutMS = 100
	h := s.Handler()
	synctest.Test(t, func(t *testing.T) {
		release := make(chan struct{})
		defer close(release)
		s.historyRuntime = map[string]*HistoryRuntime{"evm:1": {sink: blockedMetricsHistory{release: release}}}
		start := time.Now()
		w := httptest.NewRecorder()
		h.ServeHTTP(w, httptest.NewRequest("GET", "/metrics", nil))
		if w.Code != 503 || time.Since(start) != 100*time.Millisecond {
			t.Fatalf("expected bounded scrape, got %d after %v", w.Code, time.Since(start))
		}
	})
}

func TestChainReadinessRechecksAfterAuthority(t *testing.T) {
	s := readinessService(t, readinessEpoch, readinessEpoch)
	s.cfg.Config.Journal.Transport = "kafka"
	s.cfg.Config.Control.RenewalMS = 100
	h := s.Handler()
	synctest.Test(t, func(t *testing.T) {
		s.checkCommittedReference = func(ctx context.Context, lease control.Lease, _ domain.SnapshotRef) error {
			if lease.Chain == "evm:56" {
				s.stores[lease.Chain].Suspend()
				return nil
			}
			<-ctx.Done()
			return errors.New("control unavailable")
		}
		checkReadiness(t, h, "/evm:56", 503, `{"chainKey":"evm:56","ready":false,"reason":"STATE_UNAVAILABLE"}`)
		checkReadiness(t, h, "/evm:1", 503, `{"chainKey":"evm:1","ready":false,"reason":"PROBE_TIMEOUT"}`)
	})
}

func TestChainReadinessIsolatesBlockedAuthority(t *testing.T) {
	s := readinessService(t, readinessEpoch, readinessEpoch)
	s.cfg.Config.Journal.Transport = "kafka"
	s.cfg.Config.Journal.TimeoutMS = 100
	h := s.Handler()
	synctest.Test(t, func(t *testing.T) {
		release := make(chan struct{})
		defer close(release)
		var fast, slow atomic.Int32
		s.checkCommittedReference = func(_ context.Context, lease control.Lease, _ domain.SnapshotRef) error {
			if lease.Chain == "evm:56" {
				slow.Add(1)
				<-release // Even ignoring cancellation cannot hold up another chain.
			} else {
				fast.Add(1)
			}
			return nil
		}
		start := time.Now()
		checkReadiness(t, h, "/chains", 200, `{"chains":[{"chainKey":"evm:56","ready":false,"reason":"PROBE_TIMEOUT"},{"chainKey":"evm:1","ready":true,"reason":""}]}`)
		if time.Since(start) != 100*time.Millisecond || fast.Load() != 1 || slow.Load() != 1 {
			t.Fatalf("expected one call per chain within the shared deadline, got %d/%d after %v", fast.Load(), slow.Load(), time.Since(start))
		}
		start = time.Now()
		checkReadiness(t, h, "/evm:1", 200, `{"chainKey":"evm:1","ready":true,"reason":""}`)
		checkReadiness(t, h, "", 200, `{"ready":true,"scope":"PARSER_STATE_SCOPE"}`)
		if !time.Now().Equal(start) {
			t.Fatal("fast chain or global probe waited for blocked authority")
		}
		checkReadiness(t, h, "/evm:56", 503, `{"chainKey":"evm:56","ready":false,"reason":"PROBE_TIMEOUT"}`)
	})
}

func TestChainReadinessAnyMatchesIndividual(t *testing.T) {
	s := readinessService(t, readinessEpoch-1000, readinessEpoch-1000)
	h := s.Handler()
	synctest.Test(t, func(t *testing.T) {
		rng := rand.New(rand.NewPCG(18, 4))
		for trial := range 200 {
			kafka := rng.IntN(2) == 1
			s.cfg.Config.Journal.Transport = "http-development"
			if kafka {
				s.cfg.Config.Journal.Transport = "kafka"
			}
			denied := make(map[string]bool)
			s.checkCommittedReference = func(_ context.Context, lease control.Lease, _ domain.SnapshotRef) error {
				if denied[lease.Chain] {
					return errors.New("denied")
				}
				return nil
			}
			anyReady := false
			for i := range s.cfg.Config.Chains {
				ch := &s.cfg.Config.Chains[i]
				ch.MaxStateAgeMS = new(uint64(999 + rng.IntN(3)))
				denied[ch.Key] = rng.IntN(2) == 1
				var deadline time.Time
				if rng.IntN(3) == 0 {
					deadline = time.Now().Add(-time.Second)
				}
				s.stores[ch.Key].SetAuthorityDeadline(deadline)
				w := httptest.NewRecorder()
				h.ServeHTTP(w, httptest.NewRequest("GET", "/health/ready/"+ch.Key, nil))
				want := deadline.IsZero() && *ch.MaxStateAgeMS >= 1000 && (!kafka || !denied[ch.Key])
				if (w.Code == 200) != want || w.Code != 200 && w.Code != 503 {
					t.Fatalf("trial %d %s expected ready=%v, got %d %s", trial, ch.Key, want, w.Code, w.Body)
				}
				anyReady = anyReady || w.Code == 200
			}
			if s.hasReadyChain(t.Context()) != anyReady {
				t.Fatalf("trial %d global readiness differs from OR=%v", trial, anyReady)
			}
			// An early Kafka success may leave the other probe unwinding.
			synctest.Wait()
		}
	})
}

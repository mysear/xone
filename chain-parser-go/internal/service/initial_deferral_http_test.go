package service

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
)

func TestInitialPoolDeferralHTTP(t *testing.T) {
	for _, scenario := range []string{"restore", "limit", "head", "disabled"} {
		t.Run(scenario, func(t *testing.T) {
			cfg := startupIsolationConfig(t)
			cfg.Token = "deferral-fixture"
			cfg.Config.Journal.TimeoutMS = 30_000
			cfg.Config.History.Enabled = false
			ch, node := startupRPCChain(t, cfg.Config.Chains[0], 31337, "")
			for _, digit := range []string{"4", "5"} {
				p := ch.Pools[0]
				p.ID = "0x" + strings.Repeat(digit, 40)
				ch.Pools = append(ch.Pools, p)
			}
			ch.BaselineAttemptBudgetMS = new(uint64(10_000))
			if scenario != "disabled" {
				ch.MaxInitialPoolDeferrals = new(uint64(1))
			}
			cfg.Config.Chains = []config.Chain{ch}
			s, err := New(cfg)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(s.Close)
			client := s.adapters[ch.Key].Client.HTTP
			upstream := client.Transport
			var failSecond atomic.Bool
			failSecond.Store(true)
			var heads, failures atomic.Int32
			// Compare actual outgoing deadlines, without sleep-based timing.
			var firstDeadline, latestDeadline atomic.Int64
			client.Transport = runtimeTestTransport(func(req *http.Request) (*http.Response, error) {
				body, err := req.GetBody()
				if err != nil {
					return nil, err
				}
				defer body.Close()
				var q struct {
					Method string
					Params []json.RawMessage
				}
				if err := json.NewDecoder(body).Decode(&q); err != nil {
					return nil, err
				}
				blocked := false
				switch q.Method {
				case "eth_getBlockByNumber":
					if string(q.Params[0]) == `"latest"` {
						heads.Add(1)
						blocked = scenario == "head"
					}
				case "eth_call":
					var call struct{ To string }
					if err := json.Unmarshal(q.Params[0], &call); err != nil {
						return nil, err
					}
					deadline, ok := req.Context().Deadline()
					if !ok {
						t.Error("unbounded state request")
					}
					firstDeadline.CompareAndSwap(0, deadline.UnixNano())
					latestDeadline.Store(deadline.UnixNano())
					blocked = call.To == ch.Pools[1].ID && failSecond.Load() ||
						call.To == ch.Pools[2].ID && scenario == "limit"
				}
				if blocked {
					failures.Add(1)
					req.Body.Close()
					return &http.Response{StatusCode: http.StatusServiceUnavailable, Header: make(http.Header),
						Body: io.NopCloser(strings.NewReader("private failure detail"))}, nil
				}
				return upstream.RoundTrip(req)
			})
			store := s.stores[ch.Key]
			ctx := context.Background()
			start := time.Now()
			err = s.Start(ctx)
			current, ready := store.Current()
			if scenario != "restore" {
				want := int32(1)
				if scenario == "limit" {
					want = 2
				}
				if err == nil || ready || store.DurableRef().JournalSeq != 0 || failures.Load() != want || heads.Load() != want {
					t.Fatalf("unexpected recovery: err=%v ready=%v heads=%d failures=%d", err, ready, heads.Load(), failures.Load())
				}
				return
			}
			if err != nil || !ready || current.Reference.JournalSeq != 1 || len(current.Pools) != 2 ||
				current.Pools[0].PoolID != ch.Pools[0].ID || current.Pools[1].PoolID != ch.Pools[2].ID {
				t.Fatalf("incorrect initial publication: %v ready=%v ref=%+v", err, ready, current.Reference)
			}
			// The first pool is read twice and the third only on the retry.
			if failures.Load() != 1 || heads.Load() != 2 || node.stateReads.Load() != 9 ||
				firstDeadline.Load() != latestDeadline.Load() || firstDeadline.Load() > start.Add(15*time.Second).UnixNano() {
				t.Fatalf("retry reused partial state or reset budget: heads=%d calls=%d deadlines=%d/%d",
					heads.Load(), node.stateReads.Load(), firstDeadline.Load(), latestDeadline.Load())
			}
			handler := s.Handler()
			base := "/internal/chains/" + ch.Key
			checkStatus := func(expected ...recoveryFailure) {
				t.Helper()
				req := httptest.NewRequest(http.MethodGet, base+"/source-status", nil)
				denied := httptest.NewRecorder()
				handler.ServeHTTP(denied, req)
				if denied.Code != http.StatusUnauthorized || strings.Contains(denied.Body.String(), ch.Pools[1].ID) {
					t.Fatal("unauthenticated deferral status", denied.Code)
				}
				req.Header.Set("Authorization", "Bearer "+cfg.Token)
				response := httptest.NewRecorder()
				handler.ServeHTTP(response, req)
				var status struct {
					Recovery struct {
						Deferred   []recoveryFailure `json:"initial_deferred_pools"`
						Configured int               `json:"configured_scope_pool_count"`
						Active     int               `json:"active_scope_pool_count"`
						TargetMS   *int64            `json:"startup_to_target_scope_ready_ms"`
						AgeMS      *uint64           `json:"online_state_age_ms"`
					} `json:"recovery"`
				}
				if response.Code != http.StatusOK || json.Unmarshal(response.Body.Bytes(), &status) != nil ||
					!slices.Equal(status.Recovery.Deferred, expected) || strings.Contains(response.Body.String(), "private failure detail") {
					t.Fatalf("unexpected deferral status %d %+v", response.Code, status.Recovery.Deferred)
				}
				if rec := status.Recovery; rec.Configured != 3 || rec.Active != 3-len(expected) ||
					rec.AgeMS == nil || (rec.TargetMS != nil) != (len(expected) == 0) {
					t.Fatalf("incorrect scope milestone: %+v", rec)
				}
			}
			reason := recoveryFailure{Code: "RPC_TRANSIENT", PoolID: ch.Pools[1].ID, Protocol: ch.Pools[1].Protocol}
			checkStatus(reason)
			ensure := func(code int) {
				t.Helper()
				body, err := json.Marshal(poolScopeRequest{PoolIDs: []string{reason.PoolID}, ExpectedGeneration: current.Reference.OnlineGeneration})
				if err != nil {
					t.Fatal(err)
				}
				req := httptest.NewRequest(http.MethodPost, base+"/ensure-pool-scope", bytes.NewReader(body))
				req.Header.Set("Authorization", "Bearer "+cfg.Token)
				response := httptest.NewRecorder()
				handler.ServeHTTP(response, req)
				if response.Code != code {
					t.Fatalf("ensure status %d: %s", response.Code, response.Body.String())
				}
			}
			ensure(http.StatusServiceUnavailable)
			if retained, ok := store.Current(); !ok || retained.Reference != current.Reference || failures.Load() != 2 {
				t.Fatal("failed expansion changed the published scope or retried a requested pool")
			}
			checkStatus(reason)
			failSecond.Store(false)
			ensure(http.StatusOK)
			expanded, ok := store.Current()
			if !ok || expanded.Reference.OnlineGeneration <= current.Reference.OnlineGeneration ||
				len(expanded.Pools) != 3 || expanded.Pools[1].PoolID != reason.PoolID {
				t.Fatal("missing restored pool")
			}
			checkStatus()
			failSecond.Store(true)
			if err := s.reanchor(ctx, ch, false); err == nil || store.DurableRef() != expanded.Reference || failures.Load() != 3 {
				t.Fatal("recovery narrowed an existing scope", err)
			}
			checkStatus()
		})
	}
}

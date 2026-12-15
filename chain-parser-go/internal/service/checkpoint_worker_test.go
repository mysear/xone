package service

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
	"xone/chain-parser-go/internal/checkpoint"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

type checkpointObjects struct {
	failedSHA                              string
	mu                                     sync.Mutex
	objects                                map[string][]byte
	fail, failPut, hold                    bool
	entered                                chan struct{}
	active, maxActive, cancelled, requests int
	failedDigestRequests                   int
}

func checkpointWorkerService(t *testing.T, interval uint64) (*Service, *checkpointObjects) {
	return checkpointWorkerServiceConfigured(t, interval, context.Background(), nil, nil)
}
func checkpointWorkerServiceConfigured(t *testing.T, interval uint64, parent context.Context, configure func(*config.Snapshot), source SnapshotSource) (*Service, *checkpointObjects) {
	t.Helper()
	objects := &checkpointObjects{objects: map[string][]byte{}, entered: make(chan struct{}, 32)}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer worker-object-token-20261117" {
			w.WriteHeader(401)
			return
		}
		objects.mu.Lock()
		objects.active++
		objects.requests++
		if objects.active > objects.maxActive {
			objects.maxActive = objects.active
		}
		rejectDigest := objects.failedSHA != "" && strings.Contains(r.URL.Path, "/"+objects.failedSHA+"/")
		if rejectDigest {
			objects.failedDigestRequests++
		}
		hold, fail := objects.hold, objects.fail || rejectDigest || (objects.failPut && r.Method == "PUT")
		objects.mu.Unlock()
		defer func() { objects.mu.Lock(); objects.active--; objects.mu.Unlock() }()
		if hold {
			select {
			case objects.entered <- struct{}{}:
			default:
			}
			<-r.Context().Done()
			objects.mu.Lock()
			objects.cancelled++
			objects.mu.Unlock()
			return
		}
		if fail {
			w.WriteHeader(503)
			return
		}
		objects.mu.Lock()
		defer objects.mu.Unlock()
		switch r.Method {
		case "GET":
			raw, ok := objects.objects[r.URL.Path]
			if !ok {
				w.WriteHeader(404)
				return
			}
			w.Write(raw)
		case "PUT":
			if r.Header.Get("If-None-Match") != "*" {
				t.Error("nonconditional upload")
				w.WriteHeader(400)
				return
			}
			if _, ok := objects.objects[r.URL.Path]; ok {
				w.WriteHeader(412)
				return
			}
			raw, e := io.ReadAll(r.Body)
			if e != nil {
				w.WriteHeader(400)
				return
			}
			objects.objects[r.URL.Path] = raw
			w.WriteHeader(201)
		default:
			w.WriteHeader(405)
		}
	}))
	t.Cleanup(server.Close)
	cfg, e := config.Load("../../config/config-test.yaml", "chain-parser-go")
	if e != nil {
		t.Fatal(e)
	}
	cfg.Config.State.Path = t.TempDir()
	cfg.Config.Journal.CheckpointStore = &config.CheckpointStore{BaseURL: server.URL, AllowPlaintext: true, PublishIntervalMS: interval}
	cfg.Config.Journal.SourceAuthTokens = map[string]string{server.URL: "worker-object-token-20261117"}
	cfg.Token = "worker-internal-api-token-20261117"
	if configure != nil {
		configure(cfg)
	}
	if source == nil {
		source = testSnapshotSource(t)
	}
	s, e := NewWithSource(cfg, source)
	if e != nil {
		t.Fatal(e)
	}
	t.Cleanup(s.Close)
	if e = s.Start(parent); e != nil {
		t.Fatal(e)
	}
	return s, objects
}
func workerWait(t *testing.T, condition func() bool) {
	t.Helper()
	deadline := time.NewTimer(4 * time.Second)
	defer deadline.Stop()
	ticker := time.NewTicker(10 * time.Millisecond)
	defer ticker.Stop()
	for {
		if condition() {
			return
		}
		select {
		case <-deadline.C:
			t.Fatal("checkpoint worker condition timed out")
		case <-ticker.C:
		}
	}
}
func workerBootstrap(t *testing.T, s *Service, offset int64) journal.Bootstrap {
	return workerBootstrapChain(t, s, "evm:31337", offset)
}
func workerBootstrapChain(t *testing.T, s *Service, key string, offset int64) journal.Bootstrap {
	t.Helper()
	store := s.stores[key]
	current, ok := store.Current()
	if !ok {
		t.Fatal("baseline absent")
	}
	current.Reference.OnlineGeneration++
	current.Reference.JournalSeq++
	if e := store.Prepare(journal.Unit{Kind: "ONLINE_BASELINE_COMMIT", Snapshot: current}); e != nil {
		t.Fatal(e)
	}
	topic := "test.worker-checkpoint"
	if key != "evm:31337" {
		topic += "." + strings.ReplaceAll(key, ":", "-")
	}
	cursor := journal.Cursor{Topic: topic, Partition: 0, Offset: offset}
	if e := store.ApplyPrepared(cursor); e != nil {
		t.Fatal(e)
	}
	return journal.Bootstrap{Snapshot: current, Cursor: cursor}
}
func workerRequest(s *Service, ctx context.Context, method, path string) *httptest.ResponseRecorder {
	request := httptest.NewRequest(method, path, nil).WithContext(ctx)
	request.Header.Set("Authorization", "Bearer "+s.cfg.Token)
	response := httptest.NewRecorder()
	s.Handler().ServeHTTP(response, request)
	return response
}
func TestCheckpointAgeMetricsFollowPublicBootstrap(t *testing.T) {
	const observed = "xone_checkpoint_observed{chain=\"evm:31337\"} "
	const age = "xone_checkpoint_age_seconds{chain=\"evm:31337\"} "
	ctx := context.Background()
	for _, remote := range []bool{false, true} {
		name := "local"
		if remote {
			name = "remote"
		}
		t.Run(name, func(t *testing.T) {
			s, objects := checkpointWorkerServiceConfigured(t, 0, ctx, func(cfg *config.Snapshot) {
				if !remote {
					cfg.Config.Journal.CheckpointStore = nil
				}
			}, nil)
			assertUnobserved := func() {
				t.Helper()
				w := workerRequest(s, ctx, "GET", "/metrics")
				if w.Code != http.StatusOK || !strings.Contains(w.Body.String(), observed+"0\n") || strings.Contains(w.Body.String(), age) {
					t.Fatal("unpublished checkpoint reported an age", w.Code, w.Body.String())
				}
			}
			assertUnobserved()
			boot := workerBootstrap(t, s, 9007199254741234)
			blockMS := boot.Snapshot.Reference.Block.TimestampMS
			assertAge := func(nowMS uint64, want string) {
				t.Helper()
				var output strings.Builder
				s.writeCheckpointAgeMetrics(&output, nowMS)
				if !strings.Contains(output.String(), observed+"1\n"+age+want+"\n") {
					t.Fatalf("want age %s, got %s", want, output.String())
				}
			}
			rejectUpload := func() {
				t.Helper()
				objects.mu.Lock()
				objects.failPut = true
				objects.mu.Unlock()
				if _, code := s.publishCheckpoints(ctx); code != "CHECKPOINT_REMOTE_PUBLICATION_FAILED" {
					t.Fatalf("expected failed upload, got %q", code)
				}
				objects.mu.Lock()
				objects.failPut = false
				objects.mu.Unlock()
			}
			if remote {
				rejectUpload()
				assertUnobserved()
			}
			for i := uint64(0); i < 2; i++ {
				result, code := s.publishCheckpoints(ctx)
				if code != "" || len(result.Public) != 1 || (len(result.Remote) == 1) != remote {
					t.Fatal("publication failed", code, result)
				}
				assertAge(blockMS-1, "0.000")
				assertAge(blockMS+12123+i*1000, []string{"12.123", "13.123"}[i])
			}
			if remote {
				workerBootstrap(t, s, 9007199254741245)
				rejectUpload()
				assertAge(blockMS+15007, "15.007")
			}
		})
	}
}

func TestCheckpointWorkerPublishesWithoutManualPOSTAndRecoversFailedUpload(t *testing.T) {
	s, objects := checkpointWorkerService(t, 100)
	workerWait(t, func() bool { return s.checkpointCycles.Load() > 0 })
	objects.mu.Lock()
	if objects.requests != 0 {
		t.Fatal("worker fabricated a cursor")
	}
	objects.fail = true
	objects.mu.Unlock()
	boot := workerBootstrap(t, s, 9007199254741013)
	workerWait(t, func() bool { return s.checkpointErrors.Load() > 0 })
	if w := workerRequest(s, context.Background(), "GET", "/internal/chains/evm:31337/checkpoint-catalog"); w.Code != 503 {
		t.Fatal(w.Code, w.Body.String())
	}
	objects.mu.Lock()
	objects.fail = false
	objects.mu.Unlock()
	var publication checkpoint.RemotePublication
	workerWait(t, func() bool {
		w := workerRequest(s, context.Background(), "GET", "/internal/chains/evm:31337/checkpoint-catalog")
		return w.Code == 200 && json.Unmarshal(w.Body.Bytes(), &publication) == nil
	})
	if publication.Reference.Reference != boot.Snapshot.Reference || publication.Reference.Cursor.NextOffset != "9007199254741013" {
		t.Fatal(publication)
	}
	current, e := s.stores["evm:31337"].Bootstrap()
	if e != nil || current.Cursor != boot.Cursor || current.Snapshot.Reference != boot.Snapshot.Reference {
		t.Fatal("checkpoint worker changed owner state or committed cursor", e)
	}
	previous := publication.ManifestSHA256
	boot = workerBootstrap(t, s, 9007199254741021)
	workerWait(t, func() bool {
		w := workerRequest(s, context.Background(), "GET", "/internal/chains/evm:31337/checkpoint-catalog")
		return w.Code == 200 && json.Unmarshal(w.Body.Bytes(), &publication) == nil && publication.ManifestSHA256 != previous
	})
	if publication.Reference.Reference != boot.Snapshot.Reference {
		t.Fatal("worker did not publish updated generation")
	}
	status := workerRequest(s, context.Background(), "GET", "/internal/checkpoints/status")
	if status.Code != 200 || !strings.Contains(status.Body.String(), `"enabled":true`) {
		t.Fatal(status.Code, status.Body.String())
	}
	s.Close()
	if s.checkpointActive.Load() {
		t.Fatal("worker survived Close")
	}
	objects.mu.Lock()
	before := objects.requests
	max := objects.maxActive
	objects.mu.Unlock()
	time.Sleep(150 * time.Millisecond)
	objects.mu.Lock()
	defer objects.mu.Unlock()
	if objects.requests != before || max != 1 {
		t.Fatal("worker queued cycles or parallelized uploads", before, objects.requests, max)
	}
}
func TestCheckpointWorkerGateCancellationAndCloseInterruptInflightUpload(t *testing.T) {
	s, objects := checkpointWorkerService(t, 100)
	objects.mu.Lock()
	objects.hold = true
	objects.mu.Unlock()
	workerBootstrap(t, s, 9007199254741017)
	select {
	case <-objects.entered:
	case <-time.After(4 * time.Second):
		t.Fatal("worker did not reach HTTP store")
	}
	// Wait over two intervals: a busy cycle cannot queue another HTTP request.
	time.Sleep(220 * time.Millisecond)
	objects.mu.Lock()
	if objects.requests != 1 || objects.maxActive != 1 {
		t.Fatal(objects.requests, objects.maxActive)
	}
	objects.mu.Unlock()
	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Millisecond)
	defer cancel()
	started := time.Now()
	w := workerRequest(s, ctx, "POST", "/internal/checkpoints")
	if w.Code != 503 || !strings.Contains(w.Body.String(), "CHECKPOINT_CANCELLED") || time.Since(started) > time.Second {
		t.Fatal(w.Code, w.Body.String())
	}
	closed := make(chan struct{})
	go func() { s.Close(); close(closed) }()
	select {
	case <-closed:
	case <-time.After(time.Second):
		t.Fatal("Close did not cancel inflight worker")
	}
	workerWait(t, func() bool {
		objects.mu.Lock()
		defer objects.mu.Unlock()
		return objects.cancelled == 1 && objects.active == 0
	})
	if s.checkpointActive.Load() {
		t.Fatal("worker not joined")
	}
	if w = workerRequest(s, context.Background(), "GET", "/internal/chains/evm:31337/checkpoint-catalog"); w.Code != 503 {
		t.Fatal("closed owner advertised a checkpoint")
	}
}
func TestCheckpointCloseAlsoCancelsManualUploadAndDisabledWorkerStaysIdle(t *testing.T) {
	s, objects := checkpointWorkerService(t, 0)
	workerBootstrap(t, s, 9007199254741023)
	if s.checkpointActive.Load() {
		t.Fatal("manual mode started a worker")
	}
	objects.mu.Lock()
	objects.hold = true
	objects.mu.Unlock()
	response := make(chan *httptest.ResponseRecorder, 1)
	go func() { response <- workerRequest(s, context.Background(), "POST", "/internal/checkpoints") }()
	select {
	case <-objects.entered:
	case <-time.After(4 * time.Second):
		t.Fatal("manual upload not started")
	}
	closed := make(chan struct{})
	go func() { s.Close(); close(closed) }()
	select {
	case <-closed:
	case <-time.After(time.Second):
		t.Fatal("Close did not cancel manual publication")
	}
	select {
	case w := <-response:
		if w.Code != 503 {
			t.Fatal(w.Code)
		}
	case <-time.After(time.Second):
		t.Fatal("manual publication survived Close")
	}
	workerWait(t, func() bool {
		objects.mu.Lock()
		defer objects.mu.Unlock()
		return objects.cancelled == 1 && objects.active == 0
	})
	if w := workerRequest(s, context.Background(), "POST", "/internal/checkpoints"); w.Code != 503 {
		t.Fatal("closed service accepted new publication")
	}
}

func TestCheckpointWorkerCancellationLeavesManualPublicationAvailable(t *testing.T) {
	s, objects := checkpointWorkerService(t, 100)
	workerWait(t, func() bool { return s.checkpointCycles.Load() > 0 })
	// Cancel only the background publisher. Canceling Start's parent is now a
	// source-lifetime stop and must also withdraw the online baseline.
	s.checkpointLifecycle.Lock()
	cancel := s.checkpointCancel
	s.checkpointLifecycle.Unlock()
	if cancel == nil {
		t.Fatal("background publisher did not register its cancellation")
	}
	cancel()
	workerWait(t, func() bool { return !s.checkpointActive.Load() })
	before := s.checkpointCycles.Load()
	workerBootstrap(t, s, 9007199254741027)
	time.Sleep(150 * time.Millisecond)
	objects.mu.Lock()
	requests := objects.requests
	objects.mu.Unlock()
	if requests != 0 || s.checkpointCycles.Load() != before {
		t.Fatal("cancelled parent left queued work", requests)
	}
	if w := workerRequest(s, context.Background(), "POST", "/internal/checkpoints"); w.Code != 200 {
		t.Fatal("worker cancellation poisoned manual publication", w.Code, w.Body.String())
	}
}

func TestCheckpointWorkerFairRotationIsolatesPersistentChainFailureAndRecovers(t *testing.T) {
	fixture := testSnapshotSource(t)
	source := func(ctx context.Context, chain config.Chain) (domain.Snapshot, error) {
		snapshot, e := fixture(ctx, chain)
		if e != nil {
			return snapshot, e
		}
		snapshot.Reference.Block.ChainKey = chain.Key
		for i := range snapshot.Pools {
			snapshot.Pools[i].ChainKey = chain.Key
		}
		snapshot.Reference.ScopeHash, e = domain.ScopeHash(snapshot.Pools)
		return snapshot, e
	}
	s, objects := checkpointWorkerServiceConfigured(t, 100, context.Background(), func(cfg *config.Snapshot) {
		other := cfg.Config.Chains[0]
		other.Key = "evm:31338"
		cfg.Config.Chains = append(cfg.Config.Chains, other)
		cfg.Config.Journal.Kafka.Topics[other.Key] = "test.worker-checkpoint.evm-31338"
	}, source)
	objects.mu.Lock()
	objects.fail = true
	objects.mu.Unlock()
	installCursor := func(key string, offset int64) journal.Bootstrap {
		store := s.stores[key]
		workerWait(t, func() bool {
			_, ready := store.CurrentReference()
			return ready
		})
		// Start returns after the first successful chain. Finish this chain's
		// startup fence before emulating its committed Kafka cursor.
		actor := s.chainLock(key)
		actor.Lock()
		defer actor.Unlock()
		prepared := workerBootstrapChain(t, s, key, offset)
		boot, err := store.Bootstrap()
		if err != nil || boot.Snapshot.Reference != prepared.Snapshot.Reference || boot.Cursor != prepared.Cursor {
			t.Fatal("checkpoint fixture lost the committed owner cursor", key, boot.Cursor, err)
		}
		return boot
	}
	bad := installCursor("evm:31337", 9007199254741031)
	healthy := installCursor("evm:31338", 9007199254741041)
	payload, e := checkpoint.EncodeBootstrap(bad, s.cfg.Config.Journal.MaxBytes)
	if e != nil {
		t.Fatal(e)
	}
	digest := sha256.Sum256(payload)
	objects.mu.Lock()
	objects.failedSHA = hex.EncodeToString(digest[:])
	objects.fail = false
	objects.mu.Unlock()
	var publication checkpoint.RemotePublication
	catalog := func(chain string) *httptest.ResponseRecorder {
		return workerRequest(s, context.Background(), "GET", "/internal/chains/"+chain+"/checkpoint-catalog")
	}
	workerWait(t, func() bool {
		w := catalog("evm:31338")
		// Either chain may be first after both bootstraps become visible.
		objects.mu.Lock()
		rejected := objects.failedDigestRequests
		objects.mu.Unlock()
		return w.Code == 200 && json.Unmarshal(w.Body.Bytes(), &publication) == nil && rejected > 0 && s.checkpointErrors.Load() > 0
	})
	if publication.Reference.Reference != healthy.Snapshot.Reference {
		t.Fatal("healthy chain published the wrong checkpoint")
	}
	if w := catalog("evm:31337"); w.Code != 503 || !strings.Contains(w.Body.String(), "CHECKPOINT_CATALOG_UNPUBLISHED") {
		t.Fatal("failed publication should leave a ready owner without an advertised checkpoint", w.Code, w.Body.String())
	}
	previous := publication.ManifestSHA256
	healthy = installCursor("evm:31338", 9007199254741043)
	workerWait(t, func() bool {
		w := catalog("evm:31338")
		return w.Code == 200 && json.Unmarshal(w.Body.Bytes(), &publication) == nil && publication.ManifestSHA256 != previous
	})
	if publication.Reference.Reference != healthy.Snapshot.Reference {
		t.Fatal("healthy updates stopped behind bad chain")
	}
	// Manual batch keeps its explicit failure response without changing worker rotation.
	if w := workerRequest(s, context.Background(), "POST", "/internal/checkpoints"); w.Code != 503 || !strings.Contains(w.Body.String(), "CHECKPOINT_REMOTE_PUBLICATION_FAILED") {
		t.Fatal(w.Code, w.Body.String())
	}
	if boot, err := s.stores["evm:31337"].Bootstrap(); err != nil || boot.Snapshot.Reference != bad.Snapshot.Reference || boot.Cursor != bad.Cursor {
		t.Fatal("checkpoint upload failure withdrew the chain owner", boot.Snapshot.Reference, err)
	}
	objects.mu.Lock()
	objects.failedSHA = ""
	objects.mu.Unlock()
	workerWait(t, func() bool {
		w := catalog("evm:31337")
		return w.Code == 200 && json.Unmarshal(w.Body.Bytes(), &publication) == nil
	})
	if publication.Reference.Reference != bad.Snapshot.Reference {
		t.Fatal("recovered chain not republished")
	}
	objects.mu.Lock()
	maximum := objects.maxActive
	objects.mu.Unlock()
	if maximum != 1 {
		t.Fatal("rotation overlapped network operations", maximum)
	}
}

func TestCheckpointWorkerLocalBudgetRejectsBeforePublicDiskAndRemoteIO(t *testing.T) {
	s, objects := checkpointWorkerServiceConfigured(t, 100, context.Background(), func(snapshot *config.Snapshot) {
		snapshot.Config.Journal.CheckpointStore.LocalBudget = &config.CheckpointBudget{MaxBytes: 1, MaxFiles: 4, MaxEntries: 8}
	}, nil)
	workerBootstrap(t, s, 9007199254741061)
	workerWait(t, func() bool { return s.checkpointErrors.Load() > 0 })
	objects.mu.Lock()
	requests := objects.requests
	objects.mu.Unlock()
	if requests != 0 {
		t.Fatal("quota rejection followed remote requests", requests)
	}
	namespace := filepath.Join(s.cfg.Config.State.Path, "checkpoints", "evm-31337", "public-v2")
	if _, e := os.Stat(namespace); !errors.Is(e, os.ErrNotExist) {
		t.Fatal("quota rejection wrote public objects", e)
	}
	if _, e := os.Stat(filepath.Dir(namespace)); !errors.Is(e, os.ErrNotExist) {
		t.Fatal("periodic path duplicated legacy JSON", e)
	}
	if w := workerRequest(s, context.Background(), "POST", "/internal/checkpoints"); w.Code != 503 || !strings.Contains(w.Body.String(), "CHECKPOINT_LOCAL_BUDGET_REJECTED") {
		t.Fatal(w.Code, w.Body.String())
	}
	objects.mu.Lock()
	defer objects.mu.Unlock()
	if objects.requests != 0 {
		t.Fatal("manual rejection sent remote data")
	}
}

func TestNormalCheckpointRetentionPlanIsAuthenticatedReadOnlyAndOwnerBound(t *testing.T) {
	policy := config.CheckpointRetention{KeepLatest: 2, MinAgeMS: 3600000, MaxRemove: 2, MaxObjects: 32, MaxEntries: 256, MaxReadBytes: 1 << 20}
	s, objects := checkpointWorkerServiceConfigured(t, 0, context.Background(), func(cfg *config.Snapshot) { cfg.Config.Journal.CheckpointStore.LocalRetention = &policy }, nil)
	boot := workerBootstrap(t, s, 9007199254741081)
	if w := workerRequest(s, context.Background(), "POST", "/internal/checkpoints"); w.Code != 200 {
		t.Fatal(w.Code, w.Body.String())
	}
	path := "/internal/chains/evm:31337/checkpoint-retention-plan"
	req := httptest.NewRequest("GET", path, nil)
	denied := httptest.NewRecorder()
	s.Handler().ServeHTTP(denied, req)
	if denied.Code != 401 {
		t.Fatal(denied.Code)
	}
	objects.mu.Lock()
	count := objects.requests
	objects.mu.Unlock()
	response := workerRequest(s, context.Background(), "GET", path)
	if response.Code != 200 {
		t.Fatal(response.Code, response.Body.String())
	}
	var plan checkpoint.RetentionPlan
	if e := json.Unmarshal(response.Body.Bytes(), &plan); e != nil {
		t.Fatal(e)
	}
	if plan.Applied || plan.PlanID == "" || plan.Reference != boot.Snapshot.Reference || plan.SelectedObjects != 0 || len(plan.Objects) != 1 || plan.Objects[0].Reason != "CURRENT_STATE" {
		t.Fatal(plan)
	}
	if output := os.Getenv("XONE_CHECKPOINT_RETENTION_PLAN_OUTPUT"); output != "" {
		if e := os.MkdirAll(output, 0700); e != nil {
			t.Fatal(e)
		}
		raw, e := json.MarshalIndent(map[string]any{"plan": plan, "http_status": response.Code, "verification_scope": "NORMAL_GO_OWNER_AUTHENTICATED_READ_ONLY_RETENTION_PLAN"}, "", "  ")
		if e != nil {
			t.Fatal(e)
		}
		if e = os.WriteFile(filepath.Join(output, "normal-owner-retention-plan.json"), raw, 0600); e != nil {
			t.Fatal(e)
		}
	}
	again := workerRequest(s, context.Background(), "GET", path)
	var repeat checkpoint.RetentionPlan
	if again.Code != 200 || json.Unmarshal(again.Body.Bytes(), &repeat) != nil || repeat.NamespaceSHA256 != plan.NamespaceSHA256 {
		t.Fatal(again.Code, again.Body.String())
	}
	objects.mu.Lock()
	if objects.requests != count {
		t.Fatal("retention preview accessed remote storage")
	}
	objects.mu.Unlock()
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if rejected := workerRequest(s, ctx, "GET", path); rejected.Code != 503 {
		t.Fatal(rejected.Code, rejected.Body.String())
	}
	s.stores["evm:31337"].SetAuthorityDeadline(time.Now().Add(-time.Second))
	if expired := workerRequest(s, context.Background(), "GET", path); expired.Code != 503 {
		t.Fatal("expired owner emitted deletion preview", expired.Code)
	}
	s.Close()
	if closed := workerRequest(s, context.Background(), "GET", path); closed.Code != 503 {
		t.Fatal(closed.Code)
	}
}

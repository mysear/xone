package main

import (
	"context"
	"path/filepath"
	"strings"
	"testing"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestReplayControlsUseExactSourceAndAnchor(t *testing.T) {
	const primary = "http://127.0.0.1:10001"
	const backup = "http://127.0.0.1:10002"
	const account = "0x1111111111111111111111111111111111111111"
	request := rpc.BlockHashControlRequest{
		Chain: "evm:10", Purpose: rpc.CurrentStateControl, AnchorHash: "0x" + strings.Repeat("a", 64), Target: account,
	}
	chain := config.Chain{Key: request.Chain, RPCURLs: []string{primary, backup}, ProviderProbe: &config.ProviderProbeConfig{Account: account}}
	sources := map[string]string{primary: "rpc-" + strings.Repeat("1", 24), backup: "rpc-" + strings.Repeat("2", 24)}
	transcript := filepath.Join(t.TempDir(), "controls.json")
	record, err := loadControlPlan(chain, sources, "startup", "", transcript, "", func() {})
	if err != nil {
		t.Fatal(err)
	}
	first, err := record.next(context.Background(), primary, request)
	if err != nil {
		t.Fatal(err)
	}
	second, err := record.next(context.Background(), primary, request)
	if err != nil || first == second {
		t.Fatalf("second draw %x, error %v", second, err)
	}
	backupRequest := request
	backupRequest.AnchorHash = "0x" + strings.Repeat("b", 64)
	backupDraw, err := record.next(context.Background(), backup, backupRequest)
	if err != nil {
		t.Fatal(err)
	}
	open := func(t *testing.T) *controlPlan {
		t.Helper()
		plan, err := loadControlPlan(chain, sources, "startup", "", "", transcript, func() {})
		if err != nil {
			t.Fatal(err)
		}
		return plan
	}
	t.Run("periodic tail may remain after both sources have been used", func(t *testing.T) {
		replay := open(t)
		got, err := replay.next(context.Background(), primary, request)
		if err != nil || got != first {
			t.Fatalf("primary draw %x, error %v", got, err)
		}
		got, err = replay.next(context.Background(), backup, backupRequest)
		if err != nil || got != backupDraw {
			t.Fatalf("backup draw %x, error %v", got, err)
		}
		audit, err := replay.finish(nil)
		if err != nil || audit.Status != "ok" || audit.Recorded != 3 || audit.Consumed != 2 || audit.Remaining != 1 {
			t.Fatalf("audit %+v, error %v", audit, err)
		}
	})
	t.Run("an unused source invalidates the replay", func(t *testing.T) {
		replay := open(t)
		if _, err := replay.next(context.Background(), primary, request); err != nil {
			t.Fatal(err)
		}
		if audit, err := replay.finish(nil); err == nil || audit.Status != "failed" {
			t.Fatalf("audit %+v, error %v", audit, err)
		}
	})
	t.Run("a different source at the same anchor fails closed", func(t *testing.T) {
		replay := open(t)
		if _, err := replay.next(context.Background(), backup, request); err == nil {
			t.Fatal("accepted an unrecorded source and anchor combination")
		}
		if _, err := replay.next(context.Background(), primary, request); err == nil {
			t.Fatal("continued after a replay mismatch")
		}
	})
	if _, err := loadControlPlan(chain, sources, "restart", "", "", transcript, func() {}); err == nil {
		t.Fatal("reused a startup transcript after restart")
	}
	if _, err := loadControlPlan(chain, sources, "startup", headStepSchedule, "", transcript, func() {}); err == nil {
		t.Fatal("accepted a transcript from a different refresh schedule")
	}

	t.Run("explicit refresh replay must consume every provider observation", func(t *testing.T) {
		scheduled := filepath.Join(t.TempDir(), "head-step-controls.json")
		saved := record.transcript
		saved.RefreshSchedule = headStepSchedule
		if err := writeControlJSON(scheduled, saved); err != nil {
			t.Fatal(err)
		}
		replay, err := loadControlPlan(chain, sources, "startup", headStepSchedule, "", scheduled, func() {})
		if err != nil {
			t.Fatal(err)
		}
		if _, err := replay.next(context.Background(), primary, request); err != nil {
			t.Fatal(err)
		}
		if _, err := replay.next(context.Background(), backup, backupRequest); err != nil {
			t.Fatal(err)
		}
		if audit, err := replay.finish(nil); err == nil || audit.Status != "failed" {
			t.Fatalf("audit %+v, error %v", audit, err)
		}
		if got, err := replay.next(context.Background(), primary, request); err != nil || got != second {
			t.Fatalf("second draw %x, error %v", got, err)
		}
		if audit, err := replay.finish(nil); err != nil || audit.Remaining != 0 {
			t.Fatalf("audit %+v, error %v", audit, err)
		}
	})
}

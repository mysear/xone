package app

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/signal"
	"syscall"
	"time"

	"google.golang.org/grpc"
	"xone/chain-parser-go/internal/analysis"
	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/observability"
	"xone/chain-parser-go/internal/rpc"
	"xone/chain-parser-go/internal/service"
)

// Run starts the service with RPC adapters unless a caller supplies a source.
func Run(cfg *config.Snapshot, source service.SnapshotSource) error {
	return run(context.Background(), cfg, func() (*service.Service, error) {
		return service.NewWithSource(cfg, source)
	})
}

// RunWithBlockHashControls is the normal RPC owner lifecycle used by the
// acceptance harness. It can provide control hashes and schedule probe refreshes.
func RunWithBlockHashControls(ctx context.Context, cfg *config.Snapshot, controls rpc.BlockHashControlSource, manualProbes bool) error {
	return RunParserAcceptance(ctx, cfg, controls, manualProbes, 0)
}

// RunParserAcceptance starts the same owner lifecycle with optional fixed
// history scheduling supplied by the dedicated loopback acceptance command.
func RunParserAcceptance(ctx context.Context, cfg *config.Snapshot, controls rpc.BlockHashControlSource, manualProbes bool, historyHeight uint64) error {
	return run(ctx, cfg, func() (*service.Service, error) {
		return service.NewParserAcceptance(cfg, controls, manualProbes, historyHeight)
	})
}

func run(parent context.Context, cfg *config.Snapshot, owner func() (*service.Service, error)) error {
	ctx, stop := signal.NotifyContext(parent, os.Interrupt, syscall.SIGTERM)
	defer stop()
	if cfg.Config.Service.Role == "analytics" {
		return analyticsJob(ctx, cfg)
	}
	transport, e := cfg.APIServerTLS()
	if e != nil {
		return e
	}
	s, e := owner()
	if e != nil {
		return e
	}
	defer s.Close()
	var stateControl *grpc.Server
	var stateListener net.Listener
	stateControlStopped := false
	if addr := cfg.Config.API.StateControlListen; addr != "" {
		stateControl, e = s.NewStateControlServer(transport)
		if e != nil {
			return e
		}
		stateListener, e = net.Listen("tcp", addr)
		if e != nil {
			return fmt.Errorf("STATE_CONTROL_LISTENER_FAILED")
		}
		defer stateListener.Close()
		defer func() {
			if !stateControlStopped {
				go stateControl.Stop()
			}
		}()
	}
	if e = s.Start(ctx); e != nil {
		return e
	}
	writeTimeout := time.Duration(cfg.Config.Journal.TimeoutMS)*time.Millisecond + time.Second
	if writeTimeout < 5*time.Second {
		writeTimeout = 5 * time.Second
	}
	server := &http.Server{Addr: cfg.Config.API.Listen, Handler: s.Handler(), TLSConfig: transport, ReadHeaderTimeout: time.Duration(cfg.Config.Journal.TimeoutMS) * time.Millisecond, ReadTimeout: 5 * time.Second, WriteTimeout: writeTimeout, MaxHeaderBytes: 16384}
	defer server.Close()
	fail := make(chan error, 1)
	go func() {
		listener, err := net.Listen("tcp", server.Addr)
		if err != nil {
			fail <- err
			return
		}
		fail <- serveAPI(server, listener)
	}()
	stateFail := make(chan error, 1)
	if stateControl != nil {
		go func() { stateFail <- stateControl.Serve(stateListener) }()
	}
	ticker := time.NewTicker(time.Duration(cfg.Config.Journal.PollMS) * time.Millisecond)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			shutdown, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			if stateControl == nil {
				return server.Shutdown(shutdown)
			}
			stateStopped := make(chan struct{})
			go func() {
				stopStateControl(shutdown, stateControl)
				close(stateStopped)
			}()
			err := server.Shutdown(shutdown)
			<-stateStopped
			stateControlStopped = true
			return err
		case e := <-fail:
			if e != http.ErrServerClosed {
				return fmt.Errorf("HTTP_LISTENER_FAILED")
			}
			return nil
		case e := <-stateFail:
			if e != nil && e != grpc.ErrServerStopped {
				return fmt.Errorf("STATE_CONTROL_LISTENER_FAILED")
			}
			return nil
		case <-ticker.C:
			s.ScheduleTick(ctx)
		case <-s.Wake():
			s.ScheduleWebsocketTicks()
		}
	}
}

func stopStateControl(ctx context.Context, server *grpc.Server) {
	done := make(chan struct{})
	go func() {
		server.GracefulStop()
		close(done)
	}()
	select {
	case <-done:
	case <-ctx.Done():
		// Force-close transports even if a graceful drain is still awaiting a
		// handler. Do not extend the process shutdown deadline.
		go server.Stop()
	}
}

func serveAPI(server *http.Server, listener net.Listener) error {
	defer listener.Close()
	if server.TLSConfig != nil {
		return server.ServeTLS(listener, "", "")
	}
	return server.Serve(listener)
}

func analyticsJob(ctx context.Context, cfg *config.Snapshot) error {
	if cfg.Config.Service.Mode != "journal" && cfg.Config.Service.Mode != "journal-continuous" {
		return fmt.Errorf("ANALYTICS_JOURNAL_REQUIRED")
	}
	logger := observability.New(os.Stdout, "chain-parser-go", "analytics", cfg.Release, cfg.PublicHash, cfg.Config.Logging)
	defer logger.Close()
	if cfg.Config.Service.Mode == "journal-continuous" {
		return analysis.RunJournalWorker(ctx, cfg, func() {
			logger.Event("info", "analytics_journal_checkpoint_published", map[string]any{"plugin_version": "candles/1", "continuous": true})
		})
	}
	if e := analysis.RunJournalJob(ctx, cfg); e != nil {
		return e
	}
	logger.Event("info", "analytics_journal_checkpoint_published", map[string]any{"plugin_version": "candles/1"})
	return nil
}

package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"os/signal"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"syscall"
	"time"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

const dependencyCaptureScope = "PARSER_DEPENDENCY_OBSERVATIONS"

var dependencyEventID = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`)

type dependencyProbe[T any] struct {
	OffsetNS       int64   `json:"offset_ns"`
	StartedUnixNS  int64   `json:"started_unix_ns"`
	FinishedUnixNS int64   `json:"finished_unix_ns"`
	ElapsedNS      int64   `json:"elapsed_ns"`
	State          *T      `json:"state"`
	Error          *string `json:"error"`
}

type dependencyRound struct {
	Kafka    dependencyProbe[journal.KafkaDependencyObservation]    `json:"kafka"`
	Postgres dependencyProbe[control.PostgresDependencyObservation] `json:"postgres"`
}

type parserDependencyCapture struct {
	Version  int               `json:"version"`
	Scope    string            `json:"scope"`
	ChainKey string            `json:"chain_key"`
	EventID  string            `json:"event_id"`
	Nonce    string            `json:"nonce"`
	Samples  []dependencyRound `json:"samples"`
}

func runParserDependencyObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-parser-dependencies", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only PostgreSQL and Kafka connection configuration")
	chain := flags.String("chain", "", "exact Parser chain key")
	event := flags.String("event-id", "", "approved takeover event ID")
	nonce := flags.String("nonce", "", "takeover sampler nonce")
	count := flags.Int("count", 0, "number of paired observations")
	intervalMS := flags.Int("interval-ms", 0, "minimum time between observation rounds")
	output := flags.String("out", "", "new dependency evidence file")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *output == "" ||
		domain.ValidateChain(*chain) != nil || !dependencyEventID.MatchString(*event) || !checkpointHex(*nonce, 16) ||
		*count < 2 || *count > 1200 || *intervalMS < 50 || *intervalMS > 60000 || (*count-1)*(*intervalMS) > 3600000 {
		return errors.New("EVIDENCE_DEPENDENCY_ARGUMENTS")
	}
	config, err := readParserCheckpointConfig(*configFile)
	if err != nil {
		return err
	}
	if config.PostgresDSNFile == "" || config.Kafka.ExpectedTopicID == "" {
		return errors.New("EVIDENCE_DEPENDENCY_CONFIG")
	}
	directory := filepath.Dir(*configFile)
	kafkaTLS, err := config.kafkaTLS(directory)
	if err != nil {
		return errors.New("EVIDENCE_DEPENDENCY_KAFKA_TLS")
	}
	dsnPath := checkpointFilePath(directory, config.PostgresDSNFile)
	dsn, err := readParserCheckpointFile(dsnPath, 8192)
	if err != nil {
		return errors.New("EVIDENCE_DEPENDENCY_DSN")
	}
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	ctx, finish := context.WithTimeout(ctx, time.Hour+2*time.Minute)
	defer finish()
	timeout := time.Duration(config.TimeoutMS) * time.Millisecond
	connect, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	pg, err := control.OpenObserverConfigured(connect, strings.TrimSpace(string(dsn)), filepath.Dir(dsnPath), config.AllowPlaintext)
	if err != nil {
		return errors.New("EVIDENCE_DEPENDENCY_POSTGRES_CONNECT")
	}
	defer pg.Close()
	reader, err := config.openKafka(connect, kafkaTLS)
	if err != nil {
		return errors.New("EVIDENCE_DEPENDENCY_KAFKA_CONNECT")
	}
	defer reader.Close()
	cancel()
	interval := time.Duration(*intervalMS) * time.Millisecond
	samples, err := collectDependencies(ctx, *count, interval, timeout, reader.ObserveDependency,
		func(ctx context.Context) (control.PostgresDependencyObservation, error) {
			return pg.ObserveDependency(ctx, *chain)
		})
	if err != nil {
		return err
	}
	data, err := json.Marshal(parserDependencyCapture{
		Version: 1, Scope: dependencyCaptureScope, ChainKey: *chain, EventID: *event, Nonce: *nonce, Samples: samples,
	})
	if err != nil || len(data) >= 4<<20 {
		return errors.New("EVIDENCE_DEPENDENCY_ENCODING")
	}
	return writeNew(*output, append(data, '\n'))
}

func collectDependencies(ctx context.Context, count int, interval, timeout time.Duration,
	kafka func(context.Context) (journal.KafkaDependencyObservation, error),
	postgres func(context.Context) (control.PostgresDependencyObservation, error),
) ([]dependencyRound, error) {
	origin := time.Now()
	if origin.UnixNano() <= 0 {
		return nil, errors.New("EVIDENCE_DEPENDENCY_CLOCK")
	}
	samples := make([]dependencyRound, count)
	for index := range samples {
		started := time.Now()
		sample := &samples[index]
		var pending sync.WaitGroup
		pending.Add(2)
		go func() {
			defer pending.Done()
			sample.Kafka = timedDependency(ctx, origin, timeout, kafka, "EVIDENCE_DEPENDENCY_KAFKA")
		}()
		go func() {
			defer pending.Done()
			sample.Postgres = timedDependency(ctx, origin, timeout, postgres, "EVIDENCE_DEPENDENCY_POSTGRES")
		}()
		pending.Wait()
		if ctx.Err() != nil {
			return nil, errors.New("EVIDENCE_DEPENDENCY_CAPTURE_INTERRUPTED")
		}
		if index+1 == count {
			break
		}
		timer := time.NewTimer(time.Until(started.Add(interval)))
		select {
		case <-ctx.Done():
			timer.Stop()
			return nil, errors.New("EVIDENCE_DEPENDENCY_CAPTURE_INTERRUPTED")
		case <-timer.C:
		}
	}
	return samples, nil
}

func timedDependency[T any](ctx context.Context, origin time.Time, timeout time.Duration,
	observe func(context.Context) (T, error), errorCode string,
) dependencyProbe[T] {
	ctx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()
	start := time.Now()
	state, err := observe(ctx)
	end := time.Now()
	probe := dependencyProbe[T]{OffsetNS: start.Sub(origin).Nanoseconds(), StartedUnixNS: start.UnixNano(),
		FinishedUnixNS: end.UnixNano(), ElapsedNS: end.Sub(start).Nanoseconds()}
	if err != nil || ctx.Err() != nil {
		probe.Error = &errorCode
	} else {
		probe.State = &state
	}
	return probe
}

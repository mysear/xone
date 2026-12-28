package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"path/filepath"
	"strings"
	"time"

	"xone/chain-parser-go/internal/control"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
)

var solanaSourceTipRoles = [...]string{"primary", "backup_first", "backup_continued"}

type solanaSourceTip struct {
	observation    parserCheckpointObservation
	unit           []byte
	source         solanaTipSource
	previous       solanaTipPosition
	previousSource solanaTipSource
}

type solanaTipPosition struct {
	reference domain.SnapshotRef
	begin     int64
	next      int64
}

type solanaTipSource struct {
	id, session, catalog string
	parentSlot           uint64
	hasFinalizedWitness  bool
}

func isSolanaSourceTipCommitKind(kind string) bool {
	return kind == "ONLINE_BASELINE_COMMIT" || kind == "BLOCK_COMMIT"
}

func selectSolanaSourceTipCommitKind(units []journal.Unit) string {
	selected := ""
	for _, unit := range units {
		if isSolanaSourceTipCommitKind(unit.Kind) {
			selected = unit.Kind
		}
	}
	return selected
}

func runSolanaSourceTipObservation(args []string) error {
	flags := flag.NewFlagSet("--observe-solana-source-tips", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	configFile := flags.String("config", "", "read-only PostgreSQL and Kafka configuration with approved topic UUID")
	chain := flags.String("chain", "", "Solana chain key")
	primary := flags.String("primary-source", "", "approved primary Yellowstone source ID")
	backup := flags.String("backup-source", "", "approved backup Yellowstone source ID")
	windowMS := flags.Int("window-ms", 0, "maximum observation window in milliseconds")
	pollMS := flags.Int("poll-ms", 100, "minimum delay between observations in milliseconds")
	output := flags.String("out", "", "new observation output directory")
	if flags.Parse(args) != nil || flags.NArg() != 0 || *configFile == "" || *output == "" ||
		domain.ValidateChain(*chain) != nil || !strings.HasPrefix(*chain, "solana:") ||
		!solanaTipID(*primary, true) || !solanaTipID(*backup, true) || *primary == *backup ||
		*windowMS < 1 || *windowMS > 3_600_000 || *pollMS < 1 || *pollMS > *windowMS {
		return errors.New("EVIDENCE_SOLANA_SOURCE_TIP_ARGUMENTS")
	}
	if _, err := os.Lstat(*output); !errors.Is(err, os.ErrNotExist) {
		return errors.New("EVIDENCE_OUTPUT_EXISTS_OR_UNAVAILABLE")
	}
	config, err := readParserCheckpointConfig(*configFile)
	if err != nil {
		return err
	}
	if config.Kafka.ExpectedTopicID == "" || config.Kafka.ExpectedTopicID == strings.Repeat("0", 32) {
		return errors.New("EVIDENCE_SOLANA_SOURCE_TIP_TOPIC_ID_REQUIRED")
	}
	if config.PostgresDSNFile == "" {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_CONFIG")
	}
	directory := filepath.Dir(*configFile)
	kafkaTLS, err := config.kafkaTLS(directory)
	if err != nil {
		return err
	}
	dsnPath := checkpointFilePath(directory, config.PostgresDSNFile)
	dsn, err := readParserCheckpointFile(dsnPath, 8192)
	if err != nil {
		return errors.New("EVIDENCE_PARSER_CHECKPOINT_DSN")
	}
	ctx, cancel := context.WithTimeout(context.Background(), time.Duration(*windowMS)*time.Millisecond)
	defer cancel()
	operationTimeout := time.Duration(config.TimeoutMS) * time.Millisecond
	setup, finishSetup := context.WithTimeout(ctx, operationTimeout)
	defer finishSetup()
	pg, err := control.OpenObserverConfigured(setup, strings.TrimSpace(string(dsn)), filepath.Dir(dsnPath), config.AllowPlaintext)
	if err != nil {
		return err
	}
	defer pg.Close()
	reader, err := config.openKafka(setup, kafkaTLS)
	if err != nil {
		return err
	}
	defer reader.Close()
	finishSetup()
	tips, err := trackSolanaSourceTips(ctx, pg, reader, config, *chain, *primary, *backup,
		operationTimeout, time.Duration(*pollMS)*time.Millisecond)
	if err != nil {
		return err
	}
	return writeSolanaSourceTips(*output, tips)
}

func trackSolanaSourceTips(ctx context.Context, pg control.Observer, reader *journal.Reader, config parserCheckpointConfig,
	chain, primary, backup string, operationTimeout, poll time.Duration) ([3]*solanaSourceTip, error) {
	var tips [3]*solanaSourceTip
	var last control.CommittedProjection
	for ctx.Err() == nil {
		operation, cancel := context.WithTimeout(ctx, operationTimeout)
		previous := last
		tip, err := sampleSolanaSourceTip(operation, pg, reader, config, chain, primary, &last)
		timedOut := operation.Err() != nil
		cancel()
		if timedOut {
			last = previous
		}
		if err != nil && !timedOut {
			return tips, err
		}
		if err == nil && !timedOut && tip != nil {
			complete, err := acceptSolanaSourceTip(&tips, tip, primary, backup)
			if err != nil || complete {
				return tips, err
			}
		}
		select {
		case <-ctx.Done():
		case <-time.After(poll):
		}
	}
	return tips, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_WINDOW_EXPIRED")
}

func sampleSolanaSourceTip(ctx context.Context, pg control.Observer, reader *journal.Reader, config parserCheckpointConfig,
	chain, primary string, last *control.CommittedProjection) (*solanaSourceTip, error) {
	started := time.Now().UnixMilli()
	projection, err := pg.ObserveCommittedProjection(ctx, chain)
	if errors.Is(err, control.ErrCommittedCheckpointNotCurrent) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if err := checkParserCheckpointJournal(projection, config.Kafka.Topic, reader.TopicID()); err != nil {
		return nil, err
	}
	if projection == *last {
		return nil, nil
	}
	var previous, newest solanaTipPosition
	var previousNativeSource, newestNativeSource string
	var matchingPosition journal.UnitPosition
	var raw []byte
	var commitSHA string
	var tipKinds []journal.Unit
	tip, position, _, err := reader.ObserveTailPayloads(ctx, func(unit *journal.Unit, at journal.UnitPosition, payload []byte, checksum string) error {
		if isParserCheckpointUnitKind(unit.Kind) {
			tipKinds = append(tipKinds, *unit)
			previous, newest = newest, solanaTipPosition{unit.Snapshot.Reference, at.BeginOffset, at.Cursor.Offset}
			previousNativeSource, newestNativeSource = newestNativeSource, ""
			if isSolanaSourceTipCommitKind(unit.Kind) {
				newestNativeSource = unit.Snapshot.Source
				if projection.Matches(unit.Snapshot.Reference) {
					matchingPosition, raw, commitSHA = at, payload, checksum
				}
			}
		}
		return nil
	})
	if err != nil {
		return nil, err
	}
	if reader.TopicID() != config.Kafka.ExpectedTopicID {
		return nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_TOPIC_ID")
	}
	if tip == nil || !projection.Matches(tip.Snapshot.Reference) {
		return nil, nil
	}
	if selectSolanaSourceTipCommitKind(tipKinds) != tip.Kind && tip.Kind != "ONLINE_SCOPE_REVOKED" {
		return nil, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_JOURNAL")
	}
	ref := tip.Snapshot.Reference
	after, err := pg.ObserveCommittedProjection(ctx, chain)
	if errors.Is(err, control.ErrCommittedCheckpointNotCurrent) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	if err := checkParserCheckpointJournal(after, config.Kafka.Topic, reader.TopicID()); err != nil {
		return nil, err
	}
	if after != projection || !after.Matches(ref) {
		return nil, nil
	}
	finished := time.Now().UnixMilli()
	if finished < started || ctx.Err() != nil {
		return nil, errors.New("EVIDENCE_PARSER_CHECKPOINT_CLOCK_OR_DEADLINE")
	}
	if tip.Kind == "ONLINE_SCOPE_REVOKED" {
		*last = projection
		return nil, nil
	}
	if !isSolanaSourceTipCommitKind(tip.Kind) || !readSolanaPairReference(ref) || position.Cursor.Topic != config.Kafka.Topic ||
		position.Cursor.Partition != 0 || position.BeginOffset < 0 || position.Cursor.Offset <= position.BeginOffset ||
		position.Cursor.Offset-position.BeginOffset < 3 {
		return nil, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_JOURNAL")
	}
	source, err := readSolanaTipSource(tip.Snapshot.Source, ref.Block)
	if err != nil {
		return nil, err
	}
	var previousSource solanaTipSource
	if source.id == primary && previousNativeSource != "" {
		// An ineligible predecessor leaves this primary unpaired. Raw source
		// metadata in the current commit still needs to decode above.
		previousSource, _ = readSolanaTipSource(previousNativeSource, previous.reference.Block)
	}
	if matchingPosition != position {
		return nil, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_PAYLOAD_POSITION")
	}
	if err := verifySolanaJournalPayload(*tip, raw, commitSHA, config.Kafka.MaxPayloadBytes); err != nil {
		return nil, err
	}
	holderHash := sha256.Sum256([]byte(projection.Holder))
	topicHash := sha256.Sum256([]byte(config.Kafka.Topic))
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	*last = projection
	return &solanaSourceTip{
		observation: parserCheckpointObservation{
			Version: parserCheckpointPayloadVersion, Scope: "PARSER_COMMITTED_CHECKPOINT", Reference: ref,
			HolderSHA256: hex.EncodeToString(holderHash[:]), TopicSHA256: hex.EncodeToString(topicHash[:]),
			TopicID: config.Kafka.ExpectedTopicID, Partition: position.Cursor.Partition, BeginOffset: position.BeginOffset,
			NextOffset: position.Cursor.Offset, UnitKind: tip.Kind, UnitSHA256: commitSHA, CommitPayloadSHA256: commitSHA,
			ObservationUnixMS: [2]int64{started, finished},
		},
		unit: raw, source: source, previous: previous, previousSource: previousSource,
	}, nil
}

func acceptSolanaSourceTip(tips *[3]*solanaSourceTip, tip *solanaSourceTip, primary, backup string) (bool, error) {
	switch tip.source.id {
	case primary:
		if tips[1] != nil {
			return false, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_BACKUP_CONTINUITY")
		}
		tips[0] = nil
		if solanaSourceTipCompletesPrimaryPair(tip) {
			tips[0] = tip
		}
		return false, nil
	case backup:
		if tips[0] == nil {
			return false, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_PRIMARY_PAIR_REQUIRED")
		}
	default:
		return false, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_SOURCE_ID")
	}
	if tips[1] == nil {
		if !solanaSourceTipExtends(tips[0], tip) || tip.source.session == tips[0].source.session ||
			tip.observation.Reference.OnlineGeneration <= tips[0].observation.Reference.OnlineGeneration {
			return false, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_FIRST_BACKUP")
		}
		tips[1] = tip
		return false, nil
	}
	first, continued := tips[1].observation.Reference, tip.observation.Reference
	if !solanaSourceTipExtends(tips[1], tip) || continued.WriterEpoch != first.WriterEpoch || continued.JournalSeq-first.JournalSeq != 1 {
		return false, errors.New("EVIDENCE_SOLANA_SOURCE_TIP_BACKUP_CONTINUITY")
	}
	tips[2] = tip
	return true, nil
}

func solanaSourceTipCompletesPrimaryPair(tip *solanaSourceTip) bool {
	before, after := tip.previous.reference, tip.observation.Reference
	return tip.previousSource.id == tip.source.id && tip.previousSource.catalog == tip.source.catalog &&
		tip.previous.begin >= 0 && tip.previous.next > tip.previous.begin && tip.previous.next-tip.previous.begin >= 3 &&
		tip.previous.next <= tip.observation.BeginOffset && readSolanaPairReference(before) &&
		before.WriterEpoch == after.WriterEpoch && before.JournalSeq < after.JournalSeq && after.JournalSeq-before.JournalSeq == 1 &&
		solanaTipBlockExtends(before, after, tip.source)
}

func solanaSourceTipExtends(before, after *solanaSourceTip) bool {
	a, b := before.observation, after.observation
	x, y := a.Reference, b.Reference
	// Match the preceding serving Unit in the same physical scan. A merely
	// parent-linked backup tip could follow a missed publication of that Bank.
	return after.previous == (solanaTipPosition{x, a.BeginOffset, a.NextOffset}) &&
		a.HolderSHA256 == b.HolderSHA256 && a.TopicSHA256 == b.TopicSHA256 && a.TopicID == b.TopicID &&
		a.Partition == b.Partition && a.NextOffset <= b.BeginOffset && a.ObservationUnixMS[1] <= b.ObservationUnixMS[0] &&
		before.source.catalog == after.source.catalog && solanaTipBlockExtends(x, y, after.source)
}

func solanaTipBlockExtends(x, y domain.SnapshotRef, source solanaTipSource) bool {
	return x.Block.ChainKey == y.Block.ChainKey && x.SchemaVersion == y.SchemaVersion && x.OwnerService == y.OwnerService &&
		x.OwnerAssignmentVersion == y.OwnerAssignmentVersion && x.CanonicalEpoch == y.CanonicalEpoch &&
		x.ScopeHash == y.ScopeHash && x.AdapterSetHash == y.AdapterSetHash &&
		x.WriterEpoch <= y.WriterEpoch && x.OnlineGeneration <= y.OnlineGeneration && x.JournalSeq < y.JournalSeq &&
		x.Block.Number < y.Block.Number && x.Block.Hash == y.Block.ParentHash && x.Block.TimestampMS <= y.Block.TimestampMS &&
		(!source.hasFinalizedWitness || source.parentSlot == x.Block.Number)
}

func solanaTipID(value string, underscore bool) bool {
	if len(value) == 0 || len(value) > 128 {
		return false
	}
	for _, c := range []byte(value) {
		if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z' || c >= '0' && c <= '9' || c == '-' || underscore && c == '_') {
			return false
		}
	}
	return true
}

func readSolanaTipSource(raw string, block domain.BlockRef) (solanaTipSource, error) {
	var source solanaTipSource
	invalid := errors.New("EVIDENCE_SOLANA_SOURCE_TIP_NATIVE_SOURCE")
	fields := solanaTipObject([]byte(raw))
	var version uint32
	var kind string
	for key, destination := range map[string]any{
		"version": &version, "kind": &kind, "source_id": &source.id, "session_id": &source.session, "catalog_identity": &source.catalog,
	} {
		if json.Unmarshal(fields[key], destination) != nil {
			return solanaTipSource{}, invalid
		}
	}
	if version != 1 || kind != "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK" || !solanaTipID(source.id, true) ||
		!solanaTipID(source.session, false) || !checkpointHex(source.catalog, 32) || source.catalog == strings.Repeat("0", 64) {
		return solanaTipSource{}, invalid
	}
	// Record the live PostgreSQL/Kafka tip even if independent finalized evidence
	// is unavailable. Qualification separately requires that evidence.
	witnessRaw := fields["finalized_witness"]
	if len(witnessRaw) == 0 || bytes.Equal(witnessRaw, []byte("null")) {
		return source, nil
	}
	witness := solanaTipObject(witnessRaw)
	var slot uint64
	var blockhash, parentHash, witnessSource string
	for key, destination := range map[string]any{
		"slot": &slot, "parent_slot": &source.parentSlot, "blockhash": &blockhash,
		"previous_blockhash": &parentHash, "source_sha256": &witnessSource,
	} {
		value := witness[key]
		if bytes.Equal(value, []byte("null")) || json.Unmarshal(value, destination) != nil {
			return solanaTipSource{}, invalid
		}
	}
	if !checkpointHex(witnessSource, 32) || witnessSource == strings.Repeat("0", 64) ||
		slot != block.Number || blockhash != block.Hash || parentHash != block.ParentHash || source.parentSlot >= slot {
		return solanaTipSource{}, invalid
	}
	source.hasFinalizedWitness = true
	return source, nil
}

func solanaTipObject(raw []byte) map[string]json.RawMessage {
	d := json.NewDecoder(bytes.NewReader(raw))
	if token, err := d.Token(); err != nil || token != json.Delim('{') {
		return nil
	}
	fields := make(map[string]json.RawMessage)
	for d.More() {
		token, err := d.Token()
		key, ok := token.(string)
		if err != nil || !ok || fields[key] != nil {
			return nil
		}
		var value json.RawMessage
		if d.Decode(&value) != nil {
			return nil
		}
		fields[key] = value
	}
	if token, err := d.Token(); err != nil || token != json.Delim('}') || d.Decode(new(json.RawMessage)) != io.EOF {
		return nil
	}
	return fields
}

func writeSolanaSourceTips(directory string, tips [3]*solanaSourceTip) error {
	if err := os.Mkdir(directory, 0700); err != nil {
		return errors.New("EVIDENCE_OUTPUT_EXISTS_OR_UNAVAILABLE")
	}
	names := make([]string, 0, 7)
	write := func(name string, raw []byte) error {
		names = append(names, name)
		return writeNew(filepath.Join(directory, name), raw)
	}
	var refs [3]domain.SnapshotRef
	err := func() error {
		for i, role := range solanaSourceTipRoles {
			tip := tips[i]
			refs[i] = tip.observation.Reference
			if err := write(role+".pb", tip.unit); err != nil {
				return err
			}
			receipt, err := json.Marshal(tip.observation)
			if err != nil {
				return errors.New("EVIDENCE_SOLANA_SOURCE_TIP_ENCODING")
			}
			if err := write(role+".json", append(receipt, '\n')); err != nil {
				return err
			}
		}
		references, err := json.Marshal(refs)
		if err != nil {
			return errors.New("EVIDENCE_SOLANA_SOURCE_TIP_ENCODING")
		}
		return write("references.json", append(references, '\n'))
	}()
	if err != nil {
		for _, name := range names {
			_ = os.Remove(filepath.Join(directory, name))
		}
		_ = os.Remove(directory)
	}
	return err
}

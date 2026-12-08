package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
	"xone/chain-parser-go/internal/service"
)

const maxControlDraws = 8192
const maxControlBytes = 8 << 20
const headStepSchedule = "head-step-v1"

type controlKey struct {
	rpc.BlockHashControlRequest
	SourceID string `json:"source_id"`
}

type controlDraw struct {
	controlKey
	Nonce       int    `json:"nonce"`
	ControlHash string `json:"control_hash"`
}

type controlTranscript struct {
	Version         int           `json:"version"`
	Phase           string        `json:"phase"`
	RefreshSchedule string        `json:"refresh_schedule,omitempty"`
	Draws           []controlDraw `json:"draws"`
}

type controlSources struct {
	Version   int    `json:"version"`
	Phase     string `json:"phase"`
	Endpoints []struct {
		URL      string `json:"url"`
		SourceID string `json:"source_id"`
	} `json:"endpoints"`
}

type controlGroup struct {
	source  string
	purpose rpc.BlockHashControlPurpose
}

type controlAudit struct {
	Version   int    `json:"version"`
	Phase     string `json:"phase"`
	Status    string `json:"status"`
	Recorded  int    `json:"recorded"`
	Consumed  int    `json:"consumed"`
	Remaining int    `json:"remaining"`
	Error     string `json:"error"`
}

type controlPlan struct {
	mu         sync.Mutex
	chain      config.Chain
	sources    map[string]string
	transcript controlTranscript
	recordPath string
	draws      map[controlKey][][32]byte
	cursor     map[controlKey]int
	seen       map[[32]byte]bool
	groups     map[controlGroup]bool
	consumed   int
	failure    error
	cancel     context.CancelFunc
}

func loadControlPlan(chain config.Chain, sources map[string]string, phase, schedule, recordPath, replayPath string, cancel context.CancelFunc) (*controlPlan, error) {
	plan := &controlPlan{
		chain: chain, sources: sources, recordPath: recordPath, cancel: cancel,
		draws: map[controlKey][][32]byte{}, cursor: map[controlKey]int{}, seen: map[[32]byte]bool{}, groups: map[controlGroup]bool{},
		transcript: controlTranscript{Version: 1, Phase: phase, RefreshSchedule: schedule, Draws: []controlDraw{}},
	}
	if recordPath != "" {
		if err := writeControlJSON(recordPath, plan.transcript); err != nil {
			return nil, err
		}
		return plan, nil
	}
	var recorded controlTranscript
	if err := readControlJSON(replayPath, maxControlBytes, &recorded); err != nil {
		return nil, err
	}
	if recorded.Version != 1 || recorded.Phase != phase || recorded.RefreshSchedule != schedule ||
		len(recorded.Draws) == 0 || len(recorded.Draws) > maxControlDraws {
		return nil, errors.New("PROBE_CONTROL_TRANSCRIPT_SCOPE")
	}
	plan.transcript = recorded
	for _, draw := range plan.transcript.Draws {
		value, err := decodeControlHash(draw.ControlHash)
		if err != nil || draw.ControlHash == draw.AnchorHash || !plan.validKey(draw.controlKey) ||
			draw.Nonce != len(plan.draws[draw.controlKey])+1 || plan.seen[value] {
			return nil, errors.New("PROBE_CONTROL_TRANSCRIPT_DRAW")
		}
		plan.seen[value] = true
		plan.draws[draw.controlKey] = append(plan.draws[draw.controlKey], value)
		plan.groups[controlGroup{source: draw.SourceID, purpose: draw.Purpose}] = false
	}
	return plan, nil
}

func (p *controlPlan) validKey(key controlKey) bool {
	if key.Chain != p.chain.Key || key.SourceID == "" {
		return false
	}
	if _, err := decodeControlHash(key.AnchorHash); err != nil {
		return false
	}
	configured := slices.ContainsFunc(p.chain.RPCURLs, func(endpoint string) bool {
		return p.sources[endpoint] == key.SourceID
	})
	if !configured {
		return false
	}
	switch key.Purpose {
	case rpc.HistoricalBalanceControl, rpc.CurrentStateControl:
		probe := p.chain.ProviderProbe
		return probe != nil && key.Target == probe.Account &&
			(key.Purpose != rpc.HistoricalBalanceControl || key.AnchorHash == probe.HistoricalHash)
	case rpc.CatalogMethodsControl:
		if p.chain.DynamicCatalog == nil || len(p.chain.DynamicCatalog.Sources) == 0 {
			return false
		}
		factory := p.chain.DynamicCatalog.Sources[0]
		return key.Target == factory.Address+"/"+service.CatalogBlockHashControlData(factory.Version)
	default:
		return false
	}
}

func (p *controlPlan) next(ctx context.Context, endpoint string, scope rpc.BlockHashControlRequest) ([32]byte, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	if p.failure != nil {
		return [32]byte{}, p.failure
	}
	if err := ctx.Err(); err != nil {
		return [32]byte{}, err
	}
	key := controlKey{BlockHashControlRequest: scope, SourceID: p.sources[endpoint]}
	if !p.validKey(key) {
		return p.fail(errors.New("PROBE_CONTROL_REQUEST_SCOPE"))
	}
	index := p.cursor[key]
	if p.recordPath != "" {
		if len(p.transcript.Draws) == maxControlDraws {
			return p.fail(errors.New("PROBE_CONTROL_TRANSCRIPT_LIMIT"))
		}
		var value [32]byte
		if _, err := rand.Read(value[:]); err != nil {
			return p.fail(err)
		}
		hash := "0x" + hex.EncodeToString(value[:])
		if value == ([32]byte{}) || p.seen[value] || hash == key.AnchorHash {
			return p.fail(errors.New("PROBE_CONTROL_HASH_COLLISION"))
		}
		p.transcript.Draws = append(p.transcript.Draws, controlDraw{controlKey: key, Nonce: index + 1, ControlHash: hash})
		if err := writeControlJSON(p.recordPath, p.transcript); err != nil {
			return p.fail(err)
		}
		p.seen[value] = true
		p.cursor[key]++
		return value, nil
	}

	values := p.draws[key]
	if index >= len(values) {
		return p.fail(fmt.Errorf("PROBE_CONTROL_REPLAY_MISSING %s/%s/%s ordinal=%d", key.SourceID, key.Purpose, key.AnchorHash, index+1))
	}
	p.cursor[key]++
	p.consumed++
	p.groups[controlGroup{source: key.SourceID, purpose: key.Purpose}] = true
	return values[index], nil
}

func (p *controlPlan) fail(err error) ([32]byte, error) {
	p.failure = err
	p.cancel()
	return [32]byte{}, err
}

func (p *controlPlan) finish(ownerErr error) (controlAudit, error) {
	p.mu.Lock()
	defer p.mu.Unlock()
	audit := controlAudit{Version: 1, Phase: p.transcript.Phase, Status: "ok", Recorded: len(p.transcript.Draws)}
	err := errors.Join(p.failure, ownerErr)
	if p.recordPath == "" {
		audit.Consumed = p.consumed
		audit.Remaining = len(p.transcript.Draws) - p.consumed
		if err == nil {
			var missing []string
			for group, consumed := range p.groups {
				if !consumed {
					missing = append(missing, group.source+"/"+string(group.purpose))
				}
			}
			if p.transcript.RefreshSchedule == headStepSchedule {
				for key, draws := range p.draws {
					if key.Purpose != rpc.CatalogMethodsControl && p.cursor[key] != len(draws) {
						missing = append(missing, key.SourceID+"/"+string(key.Purpose)+"/"+key.AnchorHash)
					}
				}
			}
			if len(missing) > 0 {
				slices.Sort(missing)
				err = fmt.Errorf("PROBE_CONTROL_REPLAY_UNCOVERED %s", strings.Join(missing, ","))
			}
		}
	}
	if err == nil && audit.Recorded == 0 {
		err = errors.New("PROBE_CONTROL_TRANSCRIPT_EMPTY")
	}
	if err != nil {
		audit.Status = "failed"
		audit.Error = err.Error()
	}
	return audit, err
}

func decodeControlHash(value string) ([32]byte, error) {
	var hash [32]byte
	if len(value) != 66 || !strings.HasPrefix(value, "0x") || value != strings.ToLower(value) {
		return hash, errors.New("PROBE_CONTROL_HASH")
	}
	if _, err := hex.Decode(hash[:], []byte(value[2:])); err != nil || hash == ([32]byte{}) {
		return hash, errors.New("PROBE_CONTROL_HASH")
	}
	return hash, nil
}

func readControlJSON(path string, limit int64, target any) error {
	info, err := os.Lstat(path)
	if err != nil {
		return err
	}
	if !info.Mode().IsRegular() || info.Size() > limit {
		return errors.New("PROBE_CONTROL_INPUT_FILE")
	}
	file, err := os.Open(path)
	if err != nil {
		return err
	}
	defer file.Close()
	raw, err := io.ReadAll(io.LimitReader(file, limit+1))
	if err != nil {
		return err
	}
	if int64(len(raw)) > limit || !uniqueJSONFields(raw) {
		return errors.New("PROBE_CONTROL_INPUT_JSON")
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	return decoder.Decode(target)
}

func uniqueJSONFields(raw []byte) bool {
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.UseNumber()
	if !uniqueJSONValue(decoder, 0) {
		return false
	}
	_, err := decoder.Token()
	return err == io.EOF
}

func uniqueJSONValue(decoder *json.Decoder, depth int) bool {
	if depth > 16 {
		return false
	}
	token, err := decoder.Token()
	if err != nil {
		return false
	}
	delim, children := token.(json.Delim)
	if !children {
		return true
	}
	if delim != '{' && delim != '[' {
		return false
	}
	seen := map[string]bool{}
	for decoder.More() {
		if delim == '{' {
			token, err = decoder.Token()
			key, ok := token.(string)
			key = strings.ToLower(key)
			if err != nil || !ok || seen[key] {
				return false
			}
			seen[key] = true
		}
		if !uniqueJSONValue(decoder, depth+1) {
			return false
		}
	}
	_, err = decoder.Token()
	return err == nil
}

func writeControlJSON(path string, value any) error {
	file, err := os.CreateTemp(filepath.Dir(path), ".probe-controls-*")
	if err != nil {
		return err
	}
	defer os.Remove(file.Name())
	err = json.NewEncoder(file).Encode(value)
	if err == nil {
		err = file.Sync()
	}
	if err = errors.Join(err, file.Close()); err != nil {
		return err
	}
	return os.Rename(file.Name(), path)
}

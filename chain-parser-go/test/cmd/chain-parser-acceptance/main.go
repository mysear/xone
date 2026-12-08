// chain-parser-acceptance runs the normal Parser owner against loopback RPCs.
package main

import (
	"context"
	"encoding/hex"
	"errors"
	"flag"
	"fmt"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/app"
	"xone/chain-parser-go/internal/config"
)

func run() error {
	path := flag.String("config", "", "Parser service configuration")
	check := flag.Bool("check-config", false, "validate the loopback owner configuration")
	sourcePath := flag.String("probe-controls-sources", "", "phase and exact loopback RPC to archived source bindings")
	recordPath := flag.String("probe-controls-record", "", "create a transcript of random block hash controls")
	replayPath := flag.String("probe-controls-replay", "", "consume the recorded exact block hash controls")
	auditPath := flag.String("probe-controls-audit", "", "write the final probe-control audit on exit")
	refreshSchedule := flag.String("probe-controls-refresh-schedule", "", "bind probe refreshes to acceptance head steps")
	historyHeight := flag.Uint64("history-fixed-height", 0, "only run the Base Slipstream history queue at this declared block height")
	flag.Parse()
	if flag.NArg() != 0 || *path == "" {
		return errors.New("PROBE_CONTROL_ARGUMENTS")
	}
	cfg, err := config.Load(*path, "chain-parser-go")
	if err != nil {
		return err
	}
	chain, endpoints, err := localOwnerEndpoints(cfg, *historyHeight)
	if err != nil {
		return err
	}
	if *check {
		if *sourcePath != "" || *recordPath != "" || *replayPath != "" || *auditPath != "" || *refreshSchedule != "" {
			return errors.New("PROBE_CONTROL_ARGUMENTS")
		}
		fmt.Println(`{"service":"chain-parser-go","valid":true,"scope":"loopback-acceptance"}`)
		return nil
	}
	if *sourcePath == "" || *auditPath == "" || (*recordPath == "") == (*replayPath == "") ||
		(*refreshSchedule != "" && *refreshSchedule != headStepSchedule) || cfg.Token == "" {
		return errors.New("PROBE_CONTROL_ARGUMENTS")
	}
	if err := requireNewOutput(*auditPath); err != nil {
		return err
	}
	if *recordPath != "" {
		first, second := filepath.Clean(*auditPath), filepath.Clean(*recordPath)
		if first == second {
			return errors.New("PROBE_CONTROL_OUTPUT_ALIAS")
		}
		if err := requireNewOutput(*recordPath); err != nil {
			return err
		}
	}
	sources, phase, err := sourceBindings(*sourcePath, endpoints)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	plan, err := loadControlPlan(chain, sources, phase, *refreshSchedule, *recordPath, *replayPath, cancel)
	if err != nil {
		audit := controlAudit{Version: 1, Phase: phase, Status: "failed", Error: err.Error()}
		return errors.Join(err, writeControlJSON(*auditPath, audit))
	}
	// A legacy replay only runs the recorded initial observation for each
	// owner process. Exact per-block anchor checks still run and the initial
	// capability evidence expires under its original age limit.
	manualProbes := *refreshSchedule == headStepSchedule || *replayPath != ""
	ownerErr := app.RunParserAcceptance(ctx, cfg, plan.next, manualProbes, *historyHeight)
	audit, err := plan.finish(ownerErr)
	return errors.Join(err, writeControlJSON(*auditPath, audit))
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

func localOwnerEndpoints(cfg *config.Snapshot, historyHeight uint64) (config.Chain, map[string]bool, error) {
	c := cfg.Config
	errConfig := errors.New("PROBE_CONTROL_LOCAL_OWNER_REQUIRED")
	if c.Service.Role != "online" || c.Service.Mode != "rpc" || c.Control.Backend != "disabled" ||
		c.Journal.Transport != "http-development" || c.Journal.CheckpointStore != nil ||
		c.API.TransactionSubmissionEnabled ||
		len(c.Chains) != 1 || !strings.HasPrefix(c.Chains[0].Key, "evm:") || !loopbackHostPort(c.API.Listen) {
		return config.Chain{}, nil, errConfig
	}
	chain := c.Chains[0]
	if chain.Websocket != nil {
		return config.Chain{}, nil, errConfig
	}
	if historyHeight == 0 {
		if c.History.Enabled {
			return config.Chain{}, nil, errConfig
		}
	} else if err := localFixedHistory(c.History, chain); err != nil {
		return config.Chain{}, nil, err
	}
	endpoints := map[string]bool{}
	for _, endpoint := range chain.RPCURLs {
		endpoints[endpoint] = true
	}
	extra := []string{chain.ProofRPCURL}
	if chain.OPOrigin != nil {
		extra = append(extra, chain.OPOrigin.L1RPCURL, chain.OPOrigin.L1ProofRPCURL)
	}
	for _, endpoint := range extra {
		if endpoint != "" {
			endpoints[endpoint] = true
		}
	}
	for endpoint := range endpoints {
		if !loopbackRPC(endpoint) {
			return config.Chain{}, nil, errConfig
		}
	}
	return chain, endpoints, nil
}

func localFixedHistory(history config.History, chain config.Chain) error {
	fail := errors.New("ACCEPTANCE_BASE_SLIPSTREAM_HISTORY_REQUIRED")
	if !history.Enabled || history.MaxShare <= 0 || history.OnlineWrite || chain.Key != "evm:8453" ||
		chain.Confirmation != "finalized" || chain.BlockIntegrity != "known-evm-native-commitments-v2" ||
		!chain.SlipstreamStateProof || chain.DynamicCatalog == nil {
		return fail
	}
	slipstream := false
	for _, source := range chain.DynamicCatalog.Sources {
		if source.Version == "aerodrome-slipstream" {
			slipstream = true
			break
		}
	}
	urls := history.EVMRPCURLs[chain.Key]
	if !slipstream || len(urls) < 2 {
		return fail
	}
	ports := make(map[string]bool, len(urls))
	for _, endpoint := range urls {
		if !loopbackRPC(endpoint) {
			return fail
		}
		u, _ := url.Parse(endpoint)
		if ports[u.Port()] {
			return fail
		}
		ports[u.Port()] = true
	}
	return nil
}

func loopbackRPC(value string) bool {
	u, err := url.Parse(value)
	return err == nil && u.Scheme == "http" && u.User == nil && !u.ForceQuery && u.RawQuery == "" && u.Fragment == "" &&
		(u.EscapedPath() == "" || u.EscapedPath() == "/") && loopbackHostPort(u.Host)
}

func loopbackHostPort(value string) bool {
	host, port, err := net.SplitHostPort(value)
	if err != nil || !net.ParseIP(host).IsLoopback() {
		return false
	}
	number, err := strconv.ParseUint(port, 10, 16)
	return err == nil && number != 0 && strconv.FormatUint(number, 10) == port
}

func sourceBindings(path string, expected map[string]bool) (map[string]string, string, error) {
	var manifest controlSources
	if err := readControlJSON(path, 64<<10, &manifest); err != nil {
		return nil, "", err
	}
	errBinding := errors.New("PROBE_CONTROL_SOURCE_BINDING")
	if manifest.Version != 1 || manifest.Phase != "startup" && manifest.Phase != "restart" ||
		len(expected) == 0 || len(manifest.Endpoints) != len(expected) {
		return nil, "", errBinding
	}
	sources, ids := map[string]string{}, map[string]bool{}
	for _, endpoint := range manifest.Endpoints {
		if !expected[endpoint.URL] || sources[endpoint.URL] != "" || !validSourceID(endpoint.SourceID) || ids[endpoint.SourceID] {
			return nil, "", errBinding
		}
		sources[endpoint.URL] = endpoint.SourceID
		ids[endpoint.SourceID] = true
	}
	return sources, manifest.Phase, nil
}

func validSourceID(value string) bool {
	if len(value) != len("rpc-")+24 || !strings.HasPrefix(value, "rpc-") || value != strings.ToLower(value) {
		return false
	}
	_, err := hex.DecodeString(value[len("rpc-"):])
	return err == nil
}

func requireNewOutput(path string) error {
	if _, err := os.Lstat(path); !errors.Is(err, os.ErrNotExist) {
		return errors.New("PROBE_CONTROL_NEW_OUTPUT_REQUIRED")
	}
	return nil
}

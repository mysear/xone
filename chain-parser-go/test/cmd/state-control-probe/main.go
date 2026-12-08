// state-control-probe checks the production StateControl API on isolated loopback owners.
package main

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"strconv"
	"strings"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"

	"xone/chain-parser-go/internal/domain"
	dexpb "xone/common/protoc/golang/dexpb"
)

const checkpointLimit = 32 << 20

type tlsFiles struct {
	CAFile   string `json:"ca_file"`
	CertFile string `json:"cert_file"`
	KeyFile  string `json:"key_file"`
}

type probeInput struct {
	OwnerOrigin   string             `json:"owner_origin"`
	ControlOrigin string             `json:"control_origin"`
	Token         string             `json:"token"`
	TLS           tlsFiles           `json:"tls"`
	PoolID        string             `json:"pool_id"`
	Topic         string             `json:"topic"`
	Reference     domain.SnapshotRef `json:"reference"`
}

type probeReport struct {
	Scope     string               `json:"scope"`
	Reference domain.SnapshotRef   `json:"reference"`
	Cursor    *dexpb.JournalCursor `json:"cursor"`
	Checks    map[string]string    `json:"checks"`
}

func loadInput(path string) (probeInput, error) {
	var input probeInput
	f, err := os.Open(path)
	if err != nil {
		return input, errors.New("open private probe input")
	}
	defer f.Close()
	info, err := f.Stat()
	if err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0077 != 0 || info.Size() > 64<<10 {
		return input, errors.New("probe input must be a private bounded file")
	}
	dec := json.NewDecoder(io.LimitReader(f, (64<<10)+1))
	dec.DisallowUnknownFields()
	if dec.Decode(&input) != nil || dec.Decode(new(any)) != io.EOF || input.Token == "" || input.PoolID == "" || input.Topic == "" {
		return input, errors.New("invalid private probe input")
	}
	return input, nil
}

func loopbackAddress(origin string) (string, error) {
	parsed, err := url.Parse(origin)
	if err != nil || parsed.Scheme != "https" || parsed.Hostname() != "localhost" || parsed.Path != "" ||
		parsed.User != nil || parsed.RawQuery != "" || parsed.ForceQuery || parsed.Fragment != "" {
		return "", errors.New("probe endpoint must be HTTPS localhost")
	}
	port, err := strconv.ParseUint(parsed.Port(), 10, 16)
	if err != nil || port == 0 {
		return "", errors.New("probe endpoint requires a loopback port")
	}
	return net.JoinHostPort("127.0.0.1", parsed.Port()), nil
}

func tlsProfile(files tlsFiles) (*tls.Config, error) {
	ca, err := os.ReadFile(files.CAFile)
	if err != nil {
		return nil, errors.New("read private probe CA")
	}
	roots := x509.NewCertPool()
	if !roots.AppendCertsFromPEM(ca) {
		return nil, errors.New("parse probe CA")
	}
	certificate, err := tls.LoadX509KeyPair(files.CertFile, files.KeyFile)
	if err != nil {
		return nil, errors.New("load private probe client identity")
	}
	return &tls.Config{ServerName: "localhost", MinVersion: tls.VersionTLS12, RootCAs: roots,
		Certificates: []tls.Certificate{certificate}}, nil
}

func controlClient(address string, profile *tls.Config) (*grpc.ClientConn, error) {
	return grpc.NewClient("passthrough:///"+address, grpc.WithNoProxy(),
		grpc.WithTransportCredentials(credentials.NewTLS(profile)),
		grpc.WithDefaultCallOptions(grpc.MaxCallRecvMsgSize(checkpointLimit)))
}

func ownerCheckpoint(ctx context.Context, input probeInput, address string, tlsProfile *tls.Config) (*dexpb.OwnerBootstrap, error) {
	transport := &http.Transport{TLSClientConfig: tlsProfile, DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		return (&net.Dialer{}).DialContext(ctx, "tcp", address)
	}}
	defer transport.CloseIdleConnections()
	client := &http.Client{Transport: transport, Timeout: 3 * time.Second, CheckRedirect: func(_ *http.Request, _ []*http.Request) error {
		return http.ErrUseLastResponse
	}}
	request, err := http.NewRequestWithContext(ctx, http.MethodGet, input.OwnerOrigin+"/internal/chains/"+
		input.Reference.Block.ChainKey+"/bootstrap", nil)
	if err != nil {
		return nil, errors.New("construct HTTPS bootstrap request")
	}
	request.Header.Set("Authorization", "Bearer "+input.Token)
	response, err := client.Do(request)
	if err != nil {
		return nil, errors.New("read authenticated HTTPS bootstrap")
	}
	defer response.Body.Close()
	if response.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("HTTPS bootstrap status %d", response.StatusCode)
	}
	raw, err := io.ReadAll(io.LimitReader(response.Body, checkpointLimit+1))
	checkpoint := new(dexpb.OwnerBootstrap)
	if err != nil || len(raw) > checkpointLimit || proto.Unmarshal(raw, checkpoint) != nil {
		return nil, errors.New("invalid HTTPS owner bootstrap")
	}
	return checkpoint, nil
}

func expectStatus(label string, err error, code codes.Code, reason string) error {
	if status.Code(err) != code || status.Convert(err).Message() != reason {
		return fmt.Errorf("%s: expected %s/%s, got %s", label, code, reason, status.Code(err))
	}
	return nil
}

func expectTLSFailure(ctx context.Context, address string, profile *tls.Config, label string, reasons ...string) error {
	config := profile.Clone()
	config.NextProtos = []string{"h2"}
	dialer := tls.Dialer{Config: config, NetDialer: &net.Dialer{Timeout: 3 * time.Second}}
	conn, err := dialer.DialContext(ctx, "tcp", address)
	if err == nil {
		_ = conn.Close()
		return fmt.Errorf("%s: TLS handshake unexpectedly succeeded", label)
	}
	for _, reason := range reasons {
		if strings.Contains(err.Error(), reason) {
			return nil
		}
	}
	return fmt.Errorf("%s: expected a certificate handshake rejection", label)
}

func scopeRequest(ctx context.Context, client dexpb.StateControlClient, request *dexpb.StateScopeRequest) (*dexpb.StateScopeResult, error) {
	for range 8 {
		result, err := client.EnsurePoolScope(ctx, request)
		if status.Convert(err).Message() != "CHAIN_ACTOR_BUSY" {
			return result, err
		}
		select {
		case <-ctx.Done():
			return nil, ctx.Err()
		case <-time.After(65 * time.Millisecond):
		}
	}
	return nil, errors.New("scope request wait budget exhausted")
}

func verifyScopes(ctx context.Context, client dexpb.StateControlClient, input probeInput, reference *dexpb.SnapshotRef, checks map[string]string) error {
	chain, generation := input.Reference.Block.ChainKey, reference.GetOnlineGeneration()
	_, invalid := client.EnsurePoolScope(ctx, &dexpb.StateScopeRequest{ChainKey: chain, ExpectedOnlineGeneration: generation})
	if err := expectStatus("empty scope", invalid, codes.InvalidArgument, "INVALID_POOL_SCOPE"); err != nil {
		return err
	}
	checks["empty_pool_scope"] = "InvalidArgument"
	request := &dexpb.StateScopeRequest{ChainKey: chain, PoolIds: []string{input.PoolID}, ExpectedOnlineGeneration: generation}
	if input.Reference.OwnerService == "chain-parser-rust" {
		_, rejected := scopeRequest(ctx, client, request)
		if err := expectStatus("scope with RPC-only Rust source", rejected, codes.Unavailable, "SCOPE_VERSIONED_SOURCE_REQUIRED"); err != nil {
			return err
		}
		checks["scope_with_rpc_only_source"] = "SCOPE_VERSIONED_SOURCE_REQUIRED"
		return nil
	}
	result, err := scopeRequest(ctx, client, request)
	if err != nil || !proto.Equal(result.GetReference(), reference) || len(result.GetPoolIds()) != 1 || result.GetPoolIds()[0] != input.PoolID {
		return fmt.Errorf("admitted Go scope did not return the fixed pool and reference: %s", status.Code(err))
	}
	checks["admitted_pool_scope"] = "OK"
	request.ExpectedOnlineGeneration = generation - 1
	_, rejected := scopeRequest(ctx, client, request)
	if err := expectStatus("old scope generation", rejected, codes.FailedPrecondition, "POOL_SCOPE_GENERATION_CHANGED"); err != nil {
		return err
	}
	checks["old_scope_generation"] = "POOL_SCOPE_GENERATION_CHANGED"
	return nil
}

func verify(ctx context.Context, input probeInput) (probeReport, error) {
	var report probeReport
	ownerAddress, err := loopbackAddress(input.OwnerOrigin)
	if err != nil {
		return report, err
	}
	controlAddress, err := loopbackAddress(input.ControlOrigin)
	if err != nil || ownerAddress == controlAddress {
		return report, errors.New("StateControl requires a distinct loopback listener")
	}
	profile, err := tlsProfile(input.TLS)
	if err != nil {
		return report, err
	}
	ref, err := domain.RefToProto(input.Reference)
	if err != nil || ref.GetOnlineGeneration() == 0 || ref.GetJournalSeq() == 0 ||
		(input.Reference.OwnerService != "chain-parser-go" && input.Reference.OwnerService != "chain-parser-rust") {
		return report, errors.New("invalid expected owner reference")
	}
	request := &dexpb.StateChainRequest{ChainKey: input.Reference.Block.ChainKey}
	conn, err := controlClient(controlAddress, profile)
	if err != nil {
		return report, errors.New("create authenticated gRPC client")
	}
	defer conn.Close()
	client := dexpb.NewStateControlClient(conn)
	auth := metadata.AppendToOutgoingContext(ctx, "authorization", "Bearer "+input.Token)
	watermark, err := client.GetWatermark(auth, request)
	if err != nil || !proto.Equal(watermark.GetReference(), ref) {
		return report, fmt.Errorf("gRPC watermark did not match the independent expected owner reference: %s", status.Code(err))
	}
	checkpoint, err := client.GetCheckpoint(auth, request)
	if err != nil || !proto.Equal(checkpoint.GetSnapshot().GetReference(), ref) {
		return report, fmt.Errorf("gRPC checkpoint did not match the independent expected owner reference: %s", status.Code(err))
	}
	cursor := checkpoint.GetCursor()
	if cursor.GetTopic() != input.Topic || cursor.GetPartition() != 0 || cursor.GetNextOffset() < 1 {
		return report, errors.New("gRPC checkpoint cursor did not match the expected topic and partition")
	}
	httpCheckpoint, err := ownerCheckpoint(ctx, input, ownerAddress, profile)
	if err != nil {
		return report, err
	}
	if !proto.Equal(httpCheckpoint, checkpoint) {
		return report, errors.New("gRPC checkpoint payload did not match HTTPS bootstrap")
	}
	checks := map[string]string{"watermark_reference": "OK", "checkpoint_payload": "MATCHES_HTTPS_BOOTSTRAP"}
	if err := verifyAccess(ctx, auth, client, request, input.PoolID, ref.GetOnlineGeneration(), controlAddress, profile, checks); err != nil {
		return report, err
	}
	if err := verifyScopes(auth, client, input, ref, checks); err != nil {
		return report, err
	}
	return probeReport{Scope: "LOCAL_CONTROLLED_STATE_CONTROL_PROBE", Reference: input.Reference, Cursor: cursor, Checks: checks}, nil
}

func verifyAccess(ctx, auth context.Context, client dexpb.StateControlClient, request *dexpb.StateChainRequest,
	poolID string, generation uint64, address string, profile *tls.Config, checks map[string]string) error {
	_, watermark := client.GetWatermark(ctx, request)
	_, checkpoint := client.GetCheckpoint(ctx, request)
	_, scope := client.EnsurePoolScope(ctx, &dexpb.StateScopeRequest{ChainKey: request.ChainKey})
	for label, failure := range map[string]error{"watermark": watermark, "checkpoint": checkpoint, "scope": scope} {
		if err := expectStatus(label+" without bearer", failure, codes.Unauthenticated, "UNAUTHORIZED"); err != nil {
			return err
		}
		checks[label+"_without_bearer"] = "Unauthenticated"
	}
	wrong := &dexpb.StateChainRequest{ChainKey: "evm:999999"}
	_, wrongWatermark := client.GetWatermark(auth, wrong)
	_, wrongCheckpoint := client.GetCheckpoint(auth, wrong)
	_, wrongScope := client.EnsurePoolScope(auth, &dexpb.StateScopeRequest{
		ChainKey: wrong.ChainKey, PoolIds: []string{poolID}, ExpectedOnlineGeneration: generation,
	})
	for label, failure := range map[string]error{"watermark": wrongWatermark, "checkpoint": wrongCheckpoint, "scope": wrongScope} {
		if err := expectStatus(label+" for unknown chain", failure, codes.NotFound, "UNKNOWN_CHAIN"); err != nil {
			return err
		}
		checks[label+"_unknown_chain"] = "NotFound"
	}
	noCert := profile.Clone()
	noCert.Certificates = nil
	// TLS 1.2 delivers the certificate rejection within the handshake. With
	// TLS 1.3 a gRPC client can see only a transport close after its Finished.
	noCert.MaxVersion = tls.VersionTLS12
	if err := expectTLSFailure(ctx, address, noCert, "no client certificate", "certificate required", "bad certificate", "handshake failure"); err != nil {
		return err
	}
	wrongHost := profile.Clone()
	wrongHost.ServerName = "wrong.localhost"
	if err := expectTLSFailure(ctx, address, wrongHost, "wrong server name", "not wrong.localhost", "not valid for any names"); err != nil {
		return err
	}
	checks["without_client_certificate"] = "TLS_CERTIFICATE_REJECTED"
	checks["wrong_server_name"] = "TLS_HOSTNAME_REJECTED"
	return nil
}

func main() {
	path := flag.String("input", "", "private JSON containing local endpoints, client credentials and the expected reference")
	flag.Parse()
	if *path == "" || flag.NArg() != 0 {
		fmt.Fprintln(os.Stderr, "state-control-probe requires --input")
		os.Exit(2)
	}
	input, err := loadInput(*path)
	if err == nil {
		ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
		defer cancel()
		var report probeReport
		report, err = verify(ctx, input)
		if err == nil {
			err = json.NewEncoder(os.Stdout).Encode(report)
		}
	}
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}

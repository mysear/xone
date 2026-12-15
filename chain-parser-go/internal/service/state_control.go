package service

import (
	"context"
	"crypto/tls"
	"errors"
	"net/http"
	"slices"
	"time"

	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/status"
	"google.golang.org/protobuf/proto"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/reducer"
	pb "xone/common/protoc/golang/dexpb"
)

type stateControl struct {
	pb.UnimplementedStateControlServer
	owner *Service
}

// NewStateControlServer serves only the current owner and requires two-way TLS
// and the same bearer authentication as the HTTP control endpoints.
func (s *Service) NewStateControlServer(transport *tls.Config) (*grpc.Server, error) {
	if transport == nil || transport.MinVersion < tls.VersionTLS12 || transport.ClientAuth != tls.RequireAndVerifyClientCert ||
		transport.ClientCAs == nil || len(transport.Certificates) != 1 || s.cfg.Token == "" {
		return nil, errors.New("STATE_CONTROL_TLS_REQUIRED")
	}
	requestLimit := s.cfg.Config.API.MaxBody
	// A scope response can echo the entire requested ID list and append its
	// reference. Checkpoint payloads separately obey the journal byte budget.
	responseLimit := max(s.cfg.Config.Journal.MaxBytes, requestLimit+4096)
	server := grpc.NewServer(
		grpc.Creds(credentials.NewTLS(transport.Clone())),
		grpc.ConnectionTimeout(3*time.Second),
		grpc.MaxRecvMsgSize(requestLimit),
		grpc.MaxSendMsgSize(responseLimit),
		grpc.MaxHeaderListSize(16384),
		grpc.UnaryInterceptor(s.authorizeStateControl),
	)
	pb.RegisterStateControlServer(server, &stateControl{owner: s})
	return server, nil
}

func (s *Service) authorizeStateControl(ctx context.Context, req any, _ *grpc.UnaryServerInfo, handle grpc.UnaryHandler) (any, error) {
	auth := metadata.ValueFromIncomingContext(ctx, "authorization")
	if len(auth) != 1 || !s.matchesAPIBearer(auth[0]) {
		return nil, status.Error(codes.Unauthenticated, "UNAUTHORIZED")
	}
	ctx, finish, err := s.beginOperation(ctx)
	if err != nil {
		return nil, status.Error(codes.Unavailable, "SERVICE_CLOSED")
	}
	defer finish()
	ctx, cancel := context.WithTimeout(ctx, time.Duration(s.cfg.Config.Journal.TimeoutMS)*time.Millisecond)
	defer cancel()
	return handle(ctx, req)
}

func (c *stateControl) chainStore(key string) (*reducer.Store, error) {
	if domain.ValidateChain(key) != nil {
		return nil, status.Error(codes.InvalidArgument, "INVALID_CHAIN_KEY")
	}
	store := c.owner.stores[key]
	if store == nil {
		return nil, status.Error(codes.NotFound, "UNKNOWN_CHAIN")
	}
	return store, nil
}

func (c *stateControl) GetWatermark(ctx context.Context, request *pb.StateChainRequest) (*pb.StateWatermark, error) {
	store, err := c.chainStore(request.GetChainKey())
	if err != nil {
		return nil, err
	}
	ref, ready := store.CurrentReference()
	if !ready || !c.owner.currentReferenceFresh(ref) {
		return nil, stateControlUnavailable(ctx, "CHAIN_NOT_READY")
	}
	committed, gaps := store.DurableRefAndHistoryGaps()
	if committed != ref {
		return nil, stateControlUnavailable(ctx, "CHAIN_NOT_READY")
	}
	wireRef, err := domain.RefToProto(ref)
	if err != nil {
		return nil, status.Error(codes.Internal, "WATERMARK_ENCODE")
	}
	result := &pb.StateWatermark{Reference: wireRef}
	for _, gap := range gaps {
		result.HistoryGaps = append(result.HistoryGaps, &pb.HistoryGap{From: gap.From, To: gap.To, Reason: gap.Reason})
	}
	if !c.owner.canServeReference(ctx, ref) {
		return nil, stateControlUnavailable(ctx, "CHAIN_NOT_READY")
	}
	return result, nil
}

func (c *stateControl) GetCheckpoint(ctx context.Context, request *pb.StateChainRequest) (*pb.OwnerBootstrap, error) {
	store, err := c.chainStore(request.GetChainKey())
	if err != nil {
		return nil, err
	}
	boot, ready := c.owner.currentBootstrap(store)
	if !ready {
		return nil, stateControlUnavailable(ctx, "BOOTSTRAP_NOT_READY")
	}
	wire, err := journal.BootstrapToProto(boot)
	if err != nil {
		return nil, status.Error(codes.Internal, "BOOTSTRAP_ENCODE")
	}
	if proto.Size(wire) > c.owner.cfg.Config.Journal.MaxBytes {
		return nil, status.Error(codes.ResourceExhausted, "BOOTSTRAP_SIZE_LIMIT")
	}
	if !c.owner.canServeReference(ctx, boot.Snapshot.Reference) {
		return nil, stateControlUnavailable(ctx, "BOOTSTRAP_NOT_READY")
	}
	return wire, nil
}

func (c *stateControl) EnsurePoolScope(ctx context.Context, request *pb.StateScopeRequest) (*pb.StateScopeResult, error) {
	key := request.GetChainKey()
	if _, err := c.chainStore(key); err != nil {
		return nil, err
	}
	scope := poolScopeRequest{
		PoolIDs: slices.Clone(request.GetPoolIds()), ExpectedGeneration: request.GetExpectedOnlineGeneration(),
	}
	var accepted *pb.SnapshotRef
	if budget := request.GetBudgetMs(); budget != 0 || request.GetExpectedReference() != nil {
		if budget == 0 || budget > c.owner.cfg.Config.Journal.TimeoutMS || request.GetExpectedReference() == nil {
			return nil, status.Error(codes.InvalidArgument, "INVALID_POOL_SCOPE_BUDGET")
		}
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, time.Duration(budget)*time.Millisecond)
		defer cancel()
		ref, err := domain.RefFromProto(request.GetExpectedReference())
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, "INVALID_POOL_SCOPE_REFERENCE")
		}
		scope.expectedReference = &ref
		// Re-encode the checked fields instead of reflecting unknown wire data.
		accepted, err = domain.RefToProto(ref)
		if err != nil {
			return nil, status.Error(codes.InvalidArgument, "INVALID_POOL_SCOPE_REFERENCE")
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, status.FromContextError(err).Err()
	}
	result, fail := c.owner.admitPoolScope(ctx, key, scope)
	if err := ctx.Err(); err != nil {
		return nil, status.FromContextError(err).Err()
	}
	if fail != nil {
		if scope.expectedReference != nil && fail.retainedScopeReady != nil && *fail.retainedScopeReady {
			return nil, status.Error(codes.Unavailable, "POOL_SCOPE_RETAINED")
		}
		switch fail.status {
		case http.StatusBadRequest:
			return nil, status.Error(codes.InvalidArgument, fail.reason)
		case http.StatusNotFound:
			return nil, status.Error(codes.NotFound, fail.reason)
		case http.StatusConflict:
			return nil, status.Error(codes.FailedPrecondition, fail.reason)
		default:
			return nil, stateControlUnavailable(ctx, fail.reason)
		}
	}
	wireRef, err := domain.RefToProto(result.Reference)
	if err != nil {
		return nil, status.Error(codes.Internal, "POOL_SCOPE_ENCODE")
	}
	return &pb.StateScopeResult{
		Reference: wireRef, PoolIds: result.PoolIDs, StrictHistoricalBankProof: result.StrictHistoricalBankProof,
		AcceptedReference: accepted,
	}, nil
}

func stateControlUnavailable(ctx context.Context, reason string) error {
	if err := ctx.Err(); err != nil {
		return status.FromContextError(err).Err()
	}
	return status.Error(codes.Unavailable, reason)
}

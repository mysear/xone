package rpc

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net/http"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"
)

type Client struct {
	HTTP              *http.Client
	URLs              []string
	MaxBytes          int
	mu                sync.Mutex
	quarantined       map[string]bool
	states            map[string]*providerState
	rateSource        *Client
	policy            Policy
	recorder          *recorderState
	blockHashControls BlockHashControlSource
	stateScope        bool
	statePeer         string
	baselinePrimary   bool
}

func New(urls []string, timeout time.Duration, maxBytes int) *Client {
	transport := http.DefaultTransport.(*http.Transport).Clone()
	transport.Proxy = nil
	return &Client{HTTP: &http.Client{Timeout: timeout, Transport: transport, CheckRedirect: func(_ *http.Request, _ []*http.Request) error { return errors.New("RPC_REDIRECT_FORBIDDEN") }}, URLs: urls, MaxBytes: maxBytes, quarantined: map[string]bool{}}
}

// WithSeparateReadLimits gives a consumer its own HTTP limits, response
// recorder, and quarantine while sharing the configured endpoint rate budgets.
func (c *Client) WithSeparateReadLimits(timeout time.Duration, maxBytes int) *Client {
	child := New(append([]string(nil), c.URLs...), timeout, maxBytes)
	child.policy = c.getPolicy()
	child.rateSource = c
	child.blockHashControls = c.blockHashControls
	return child
}

type rpcResponse struct {
	JSONRPC string          `json:"jsonrpc"`
	ID      int             `json:"id"`
	Result  json.RawMessage `json:"result"`
	Error   *struct {
		Code    int    `json:"code"`
		Message string `json:"message"`
	} `json:"error"`
}

func (c *Client) callURL(ctx context.Context, url, method string, params any, out any, validate func(any) error) error {
	b, e := encodeRequest(method, params)
	if e != nil {
		return errors.New("RPC_REQUEST_ENCODING")
	}
	req, e := http.NewRequestWithContext(ctx, http.MethodPost, url, bytes.NewReader(b))
	if e != nil {
		return errors.New("RPC_URL_INVALID")
	}
	req.Header.Set("Content-Type", "application/json")
	res, e := c.HTTP.Do(req)
	if e != nil {
		gated := errors.Is(e, ErrProviderGate)
		if res == nil && !gated {
			if err := c.recordTransportFailure(ctx, endpointID(url), method, b, "request", e); err != nil {
				return err
			}
		}
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if errors.Is(e, context.DeadlineExceeded) {
			return context.DeadlineExceeded
		}
		if gated {
			// This endpoint was filtered locally. Keep the existing retry and
			// failover policy without publishing the HTTP wrapper or its URL.
			return &CallError{Class: Transient, Code: ErrProviderGate.Error(), Cause: ErrProviderGate}
		}
		return newNetworkFailure("request", e)
	}
	defer res.Body.Close()
	if res.StatusCode == http.StatusTooManyRequests || res.StatusCode == http.StatusServiceUnavailable {
		now := time.Now()
		if until := retryAfterDeadline(res.Header.Get("Retry-After"), now); until.After(now) {
			c.state(url).budget.deferUntil(until)
		}
	}
	requestBytes := b
	b, e = io.ReadAll(io.LimitReader(res.Body, int64(c.MaxBytes)+1))
	if e != nil {
		if err := c.recordTransportFailure(ctx, endpointID(url), method, requestBytes, "body", e); err != nil {
			return err
		}
	} else if len(b) <= c.MaxBytes {
		if err := c.recordResponse(ctx, endpointID(url), method, requestBytes, b, res.StatusCode); err != nil {
			return err
		}
	} else {
		failure := TransportFailure{Phase: "body", Reason: "response_limit", ResponseLimit: c.MaxBytes}
		if err := c.recordTransportObservation(ctx, endpointID(url), method, requestBytes, failure); err != nil {
			return err
		}
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if e != nil {
		return newNetworkFailure("body", e)
	}
	if len(b) > c.MaxBytes {
		return ErrResponseLimit
	}
	if res.StatusCode != 200 {
		if res.StatusCode == http.StatusBadRequest && method == "eth_getProof" {
			var reply rpcResponse
			if json.Unmarshal(b, &reply) == nil && reply.JSONRPC == "2.0" && reply.ID == 1 &&
				reply.Result == nil && reply.Error != nil && reply.Error.Code == 27 {
				height, found := strings.CutPrefix(reply.Error.Message, "Unknown state. First available state is ")
				if number, err := strconv.ParseUint(height, 10, 64); found && err == nil && strconv.FormatUint(number, 10) == height {
					return &CallError{Class: Unavailable, Code: ErrProofBlockStateUnavailable.Error(), Cause: ErrProofBlockStateUnavailable}
				}
			}
		}
		return fmt.Errorf("RPC_HTTP_%d", res.StatusCode)
	}
	if batch, ok := params.(ethCallBatch); ok {
		values, err := decodeEthCallBatch(b, len(batch))
		if err != nil {
			return err
		}
		if validate != nil {
			if err := validate(&values); err != nil {
				return err
			}
		}
		if err = ctx.Err(); err != nil {
			return err
		}
		*out.(*[]string) = values
		return nil
	}
	var response rpcResponse
	if json.Unmarshal(b, &response) != nil || response.JSONRPC != "2.0" || response.ID != 1 {
		return errors.New("RPC_INVALID_ENVELOPE")
	}
	if response.Error != nil {
		if method == "eth_getProof" && response.Result != nil {
			return errors.New("RPC_INVALID_ENVELOPE")
		}
		code := fmt.Sprintf("RPC_ERROR_%d", response.Error.Code)
		if response.Error.Code == -32602 && strings.HasPrefix(response.Error.Message, "Archive requests require a personal token.") {
			return &CallError{Class: AccessDenied, Code: "RPC_ARCHIVE_ACCESS_DENIED"}
		}
		if method == "eth_getProof" && (response.Error.Code == -32602 || response.Error.Code == -32603) &&
			response.Error.Message == "distance to target block exceeds maximum proof window" {
			return &CallError{Class: Unavailable, Code: "RPC_PROOF_WINDOW_UNAVAILABLE"}
		}
		if method == "eth_getProof" && response.Error.Code == 1 && response.Error.Message == "no available upstreams to process a request" {
			return &CallError{Class: Transient, Code: code}
		}
		if height, found := strings.CutPrefix(response.Error.Message, "no state found for block number "); method == "eth_getProof" && response.Error.Code == -32603 && found {
			if number, parseErr := strconv.ParseUint(height, 10, 64); parseErr == nil && strconv.FormatUint(number, 10) == height {
				return &CallError{Class: Unavailable, Code: ErrProofBlockStateUnavailable.Error(), Cause: ErrProofBlockStateUnavailable}
			}
		}
		// Public dRPC and OnFinality gateways can report throttling in a
		// successful HTTP response.
		if response.Error.Code == 15 && response.Error.Message == "You reached Public endpoint rate limit, please upgrade to paid plan" ||
			response.Error.Code == -32029 && strings.HasPrefix(response.Error.Message, "Too Many Requests, Please apply an OnFinality API key") {
			return &CallError{Class: RateLimited, Code: code}
		}
		if response.Error.Code == 3 && missingRequestedBlockHash(method, params, response.Error.Message) {
			return &CallError{Class: Unavailable, Code: code, Cause: errRequestedBlockHashNotFound}
		}
		return errors.New(code)
	}
	if len(response.Result) == 0 || string(response.Result) == "null" {
		return errors.New("RPC_NULL_RESULT")
	}
	if method == "eth_getBlockByNumber" && fixedBlockRead(method, params) {
		var block struct {
			Number string `json:"number"`
		}
		if json.Unmarshal(response.Result, &block) != nil {
			return errors.New("RPC_RESULT_INVALID")
		}
		requested := params.([]any)[0].(string)
		// Identity probes can verify a configured genesis hash from a
		// hash-only response. Full consumers still validate the block layout.
		if block.Number != requested && !(requested == "0x0" && len(block.Number) == 0) {
			return ErrBlockHeightMismatch
		}
	}
	// Validate in isolation before touching the caller. Standard JSON type
	// errors from a failed endpoint must not taint later failover results.
	// The final decode preserves the existing successful JSON merge semantics.
	destination := reflect.ValueOf(out)
	if !destination.IsValid() || destination.Kind() != reflect.Pointer || destination.IsNil() {
		return errors.New("RPC_RESULT_INVALID")
	}
	staged := reflect.New(destination.Elem().Type())
	if json.Unmarshal(response.Result, staged.Interface()) != nil {
		return errors.New("RPC_RESULT_INVALID")
	}
	if validate != nil {
		if err := validate(staged.Interface()); err != nil {
			return err
		}
	}
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if validate != nil {
		destination.Elem().Set(staged.Elem())
		return nil
	}
	if json.Unmarshal(response.Result, out) != nil {
		return errors.New("RPC_RESULT_INVALID")
	}
	return nil
}

func retryAfterDeadline(value string, now time.Time) time.Time {
	const maxDelay = time.Minute
	value = strings.TrimSpace(value)
	if seconds, err := strconv.ParseUint(value, 10, 64); err == nil {
		return now.Add(time.Duration(min(seconds, uint64(maxDelay/time.Second))) * time.Second)
	}
	if date, err := http.ParseTime(value); err == nil {
		return now.Add(min(date.Sub(now), maxDelay))
	}
	return time.Time{}
}
func missingRequestedBlockHash(method string, params any, message string) bool {
	switch method {
	case "eth_getBalance", "eth_getCode", "eth_getStorageAt", "eth_call":
	default:
		return false
	}
	args, ok := params.([]any)
	if !ok || len(args) < 2 {
		return false
	}
	ref, ok := args[len(args)-1].(map[string]any)
	if !ok || ref["requireCanonical"] != true {
		return false
	}
	hash, ok := ref["blockHash"].(string)
	if !ok || len(hash) != 66 || !strings.HasPrefix(hash, "0x") || message != "block not found: hash "+hash {
		return false
	}
	_, err := hex.DecodeString(hash[2:])
	return err == nil
}

func (c *Client) Call(ctx context.Context, method string, params any, out any) error {
	_, err := c.CallWithProvider(ctx, method, params, out)
	return err
}

// CallWithProvider returns the endpoint ID that produced the result. Use this
// ID in raw evidence ownership; IDs do not certify independent failure domains.
func (c *Client) CallWithProvider(ctx context.Context, method string, params any, out any) (string, error) {
	return c.callWithProvider(ctx, method, params, out, nil)
}

// CallValidated checks a decoded result before accepting a provider response.
// The output is updated only after validation succeeds.
func CallValidated[T any](ctx context.Context, c *Client, method string, params any, out *T, validate func(*T) error) (string, error) {
	return c.callWithProvider(ctx, method, params, out, func(staged any) error {
		return validate(staged.(*T))
	})
}

func (c *Client) callWithProvider(ctx context.Context, method string, params any, out any, validate func(any) error) (string, error) {
	ctx, cancel := callContext(ctx, c.HTTP.Timeout)
	defer cancel()
	if ctx.Err() != nil {
		return "", ctx.Err()
	}
	var urls []string
	seen := map[string]bool{}
	for _, url := range c.URLs {
		skip := c.isQuarantined(url)
		if !skip && !seen[url] {
			urls = append(urls, url)
			seen[url] = true
		}
	}
	if len(urls) == 0 {
		return "", errors.New("NO_HEALTHY_PROVIDER")
	}
	preferStatePeer := c.stateScope && (method == "eth_call" || method == "eth_getCode")
	var peer, promotedPeer string
	if preferStatePeer {
		c.mu.Lock()
		peer = c.statePeer
		c.mu.Unlock()
	}
	// Pinned clients opt in only for primary reads. Witnesses and
	// auxiliary proof clients retain their independent source selection.
	var read *BaselineRead
	if len(c.URLs) > 1 || c.baselinePrimary {
		read, _ = ctx.Value(baselineReadKey{}).(*BaselineRead)
	}
	if read != nil && (peer == "" || !slices.Contains(urls, peer)) {
		for _, url := range urls {
			if endpointID(url) == read.preferred {
				peer = url
				break
			}
		}
	}
	if peer != "" {
		for i := 1; i < len(urls); i++ {
			if urls[i] == peer {
				copy(urls[1:i+1], urls[:i])
				urls[0] = peer
				promotedPeer = peer
				break
			}
		}
	}
	p := c.getPolicy()
	retryUnavailable := p.MaxAttempts > 0 && fixedBlockRead(method, params)
	max := p.MaxAttempts
	if max == 0 {
		max = len(urls)
	}
	var last error
	var lastID string
	// Capability is endpoint-specific for bulk receipts. The caller can switch
	// to per-transaction reads when every eligible endpoint lacks the method.
	probeBulkReceipts := method == "eth_getBlockReceipts" && fixedBlockRead(method, params)
	var unsupportedErr error
	var unsupportedID string
	unsupportedProviders := 0
	disabled := map[string]bool{}
	attempts := 0
	for round := 0; attempts < max; round++ {
		retryable := false
		for _, url := range urls {
			if disabled[url] || c.isQuarantined(url) {
				continue
			}
			if attempts >= max {
				break
			}
			var started time.Time
			if read != nil {
				started = time.Now()
			}
			attemptErr := c.attemptValidated(ctx, url, method, params, out, validate)
			if errors.Is(attemptErr, errProviderCooling) {
				// Local deferral does not consume a network attempt.
				disabled[url] = true
				if last == nil {
					last, lastID = attemptErr, endpointID(url)
				}
				continue
			}
			attempts++
			if read != nil && !errors.Is(attemptErr, ErrRecordingFailed) && !errors.Is(attemptErr, context.Canceled) {
				read.observe(endpointID(url), attemptErr == nil, started)
			}
			if probeBulkReceipts && Classify(attemptErr) == Unsupported {
				unsupportedErr, unsupportedID = attemptErr, endpointID(url)
				unsupportedProviders++
				disabled[url] = true
				continue
			}
			lastID = endpointID(url)
			last = attemptErr
			if last == nil {
				if preferStatePeer {
					c.mu.Lock()
					c.statePeer = url
					c.mu.Unlock()
				}
				return endpointID(url), nil
			}
			if errors.Is(last, ErrRecordingFailed) {
				return lastID, last
			}
			switch Classify(last) {
			case Canceled, Deadline:
				return endpointID(url), last
			case InvalidRequest, Unsupported:
				if url != promotedPeer {
					return endpointID(url), last
				}
				// The preferred peer may lack this method or selector.
				disabled[url] = true
			case Transient, RateLimited:
				retryable = true
			case Unavailable:
				if retryUnavailable && last.Error() == "RPC_ERROR_-32000" {
					retryable = true
				} else {
					disabled[url] = true
				}
			default:
				disabled[url] = true
			}
		}
		if !retryable || attempts >= max {
			break
		}
		if err := backoff(ctx, p, round); err != nil {
			return lastID, err
		}
	}
	if probeBulkReceipts && unsupportedProviders == len(urls) {
		return unsupportedID, unsupportedErr
	}
	if last == nil && unsupportedErr != nil {
		return unsupportedID, errors.New("RPC_BULK_RECEIPTS_CAPABILITY_UNCONFIRMED")
	}
	return lastID, last
}

// These requests name a fixed block. Providers can use -32000 for temporary
// unavailability, so allow another attempt when a retry policy is configured.
func fixedBlockRead(method string, params any) bool {
	args, ok := params.([]any)
	if !ok || len(args) == 0 {
		return false
	}
	ref, ok := args[0].(string)
	if !ok || !strings.HasPrefix(ref, "0x") {
		return false
	}
	switch method {
	case "eth_getBlockByNumber":
		if len(args) != 2 {
			return false
		}
		_, validFlag := args[1].(bool)
		height, err := strconv.ParseUint(ref[2:], 16, 64)
		return validFlag && err == nil && strconv.FormatUint(height, 16) == ref[2:]
	case "eth_getBlockReceipts":
		if len(args) != 1 || len(ref) != 66 {
			return false
		}
		_, err := hex.DecodeString(ref[2:])
		return err == nil
	default:
		return false
	}
}

func (c *Client) VerifyEVM(ctx context.Context, chain, genesis string) error {
	_, err := c.verifyEVM(ctx, chain, genesis)
	return err
}

// Identity refresh must contact its own endpoint, including one that was
// previously quarantined. Only transport and provider throttling errors retry.
func (c *Client) readIdentity(ctx context.Context, url, method string, params []any, out any) error {
	policy := c.getPolicy()
	maxAttempts := max(1, policy.MaxAttempts)
	for attempt := 0; ; attempt++ {
		err := c.attempt(ctx, url, method, params, out)
		class := Classify(err)
		if attempt+1 >= maxAttempts || (class != Transient && class != RateLimited) {
			return err
		}
		if err := backoff(ctx, policy, attempt); err != nil {
			return err
		}
	}
}

func (c *Client) verifyEVM(ctx context.Context, chain, genesis string) (map[string]bool, error) {
	return c.verifyEVMEndpoints(ctx, chain, genesis, c.URLs)
}

// RefreshEVMQuarantined retries endpoints that lack a current identity due to
// an operational failure. It leaves already qualified endpoints untouched.
func (c *Client) RefreshEVMQuarantined(ctx context.Context, chain, genesis string) (bool, error) {
	var urls []string
	for _, url := range c.URLs {
		if !c.isQuarantined(url) {
			continue
		}
		state := c.state(url)
		state.mu.Lock()
		class := state.obs.LastClass
		state.mu.Unlock()
		if class != IdentityMismatch {
			urls = append(urls, url)
		}
	}
	if len(urls) == 0 {
		return false, nil
	}
	verified, err := c.verifyEVMEndpoints(ctx, chain, genesis, urls)
	var unavailable *CallError
	if errors.As(err, &unavailable) && unavailable.Code == "RPC_IDENTITY_NO_HEALTHY_PROVIDER" {
		return false, nil
	}
	return len(verified) > 0, err
}

func (c *Client) verifyEVMEndpoints(ctx context.Context, chain, genesis string, urls []string) (map[string]bool, error) {
	ctx, cancel := callContext(ctx, c.HTTP.Timeout)
	defer cancel()
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	id := strings.TrimPrefix(chain, "evm:")
	expected, ok := new(big.Int).SetString(id, 10)
	if !ok || !strings.HasPrefix(chain, "evm:") || expected.Sign() < 0 {
		return nil, errors.New("INVALID_CHAIN_KEY")
	}
	verified := make(map[string]bool, len(urls))
	var lastIdentityError error
	pending := map[string]bool{}
	for _, url := range urls {
		pending[url] = true
	}
	deadline, _ := ctx.Deadline()
	for _, url := range urls {
		if !pending[url] {
			continue
		}
		if ctx.Err() != nil {
			return verified, ctx.Err()
		}
		// Give each remaining endpoint time to establish its own identity.
		endpointCtx, endpointCancel := context.WithTimeout(ctx, time.Until(deadline)/time.Duration(len(pending)))
		delete(pending, url)
		var got string
		e := c.readIdentity(endpointCtx, url, "eth_chainId", []any{}, &got)
		if errors.Is(e, ErrRecordingFailed) {
			endpointCancel()
			return nil, e
		}
		if e == nil {
			n, valid := new(big.Int).SetString(strings.TrimPrefix(got, "0x"), 16)
			if !valid || n.Cmp(expected) != 0 {
				e = errors.New("RPC_WRONG_CHAIN")
			}
		}
		if e == nil {
			e = VerifyEVMGenesis(genesis, func(method string, params []any) (json.RawMessage, error) {
				var raw json.RawMessage
				err := c.readIdentity(endpointCtx, url, method, params, &raw)
				return raw, err
			})
		}
		endpointCancel()
		if errors.Is(e, ErrRecordingFailed) {
			return nil, e
		}
		if errors.Is(ctx.Err(), context.Canceled) {
			// The caller withdrew the read. Preserve the last identity
			// observation rather than quarantining an interrupted endpoint.
			return verified, ctx.Err()
		}
		class := Classify(e)
		s := c.state(url)
		c.mu.Lock()
		s.mu.Lock()
		quarantined := e != nil
		if class == BudgetExceeded && !s.obs.Quarantined &&
			s.verifiedChain == chain && strings.EqualFold(s.verifiedGenesis, genesis) {
			// A local throttle supplies no new identity evidence. Retain
			// an existing match, but fence an endpoint never verified.
			quarantined = false
		}
		if e == nil {
			s.verifiedChain, s.verifiedGenesis = chain, genesis
		}
		s.obs.Quarantined = quarantined
		if quarantined && class == BudgetExceeded {
			s.obs.LastClass = BudgetExceeded
		}
		if class == IdentityMismatch {
			s.obs.LastClass = IdentityMismatch
			s.obs.Failures++
		}
		s.mu.Unlock()
		if c.quarantined == nil {
			c.quarantined = map[string]bool{}
		}
		c.quarantined[url] = quarantined
		c.mu.Unlock()
		if e != nil {
			lastIdentityError = e
		}
		if e == nil {
			verified[url] = true
		}
	}
	if ctx.Err() != nil {
		return verified, ctx.Err()
	}
	if len(verified) == 0 {
		return nil, &CallError{Class: Classify(lastIdentityError), Code: "RPC_IDENTITY_NO_HEALTHY_PROVIDER", Cause: lastIdentityError}
	}
	return verified, nil
}

var ErrWrongGenesis = errors.New("RPC_WRONG_GENESIS")
var ErrBlockHeightMismatch = errors.New("BLOCK_HEIGHT_MISMATCH")

// VerifyEVMGenesis checks the configured genesis on an already selected
// endpoint. Some public gateways forbid height zero but serve the fixed hash.
func VerifyEVMGenesis(genesis string, read func(string, []any) (json.RawMessage, error)) error {
	raw, err := read("eth_getBlockByNumber", []any{"0x0", false})
	byHash := err != nil && (err.Error() == "RPC_HTTP_403" || err.Error() == "RPC_ARCHIVE_ACCESS_DENIED") && isEVMHash(genesis)
	if byHash {
		raw, err = read("eth_getBlockByHash", []any{genesis, false})
	}
	if err != nil {
		return err
	}
	var block struct {
		Hash   string `json:"hash"`
		Number string `json:"number"`
	}
	if json.Unmarshal(raw, &block) != nil || !strings.EqualFold(block.Hash, genesis) || (byHash && block.Number != "0x0") {
		return ErrWrongGenesis
	}
	return nil
}

// SameEVMHash treats valid 32-byte hex hashes as bytes. Non-hash aliases used
// by explicit debug fixtures remain case-sensitive strings.
func SameEVMHash(a, b string) bool {
	if !isEVMHash(a) || !isEVMHash(b) {
		return a == b
	}
	return strings.EqualFold(a, b)
}

func isEVMHash(hash string) bool {
	if len(hash) != 66 || !strings.HasPrefix(hash, "0x") {
		return false
	}
	_, err := hex.DecodeString(hash[2:])
	return err == nil
}

// ConfirmEVMBlock requires agreement from at least two distinct, non-quarantined
// configured endpoints. URL distinctness does not establish independent failure
// domains or consensus. It is used for fork recovery, never as a provider vote
// that can silently outvote a conflicting response.
func (c *Client) ConfirmEVMBlock(ctx context.Context, number uint64, hash, parent string) error {
	return c.confirmEVMBlock(ctx, number, hash, parent, "")
}

// ConfirmEVMBlockAtTime also checks the timestamp used to price the block.
func (c *Client) ConfirmEVMBlockAtTime(ctx context.Context, number uint64, hash, parent string, timestampMS uint64) error {
	if timestampMS%1000 != 0 {
		return errors.New("TIMESTAMP_INVALID")
	}
	return c.confirmEVMBlock(ctx, number, hash, parent, fmt.Sprintf("0x%x", timestampMS/1000))
}

func (c *Client) confirmEVMBlock(ctx context.Context, number uint64, hash, parent, timestamp string) error {
	ctx, cancel := callContext(ctx, c.HTTP.Timeout)
	defer cancel()
	seen := map[string]bool{}
	confirmed := 0
	deferred := false
	tag := fmt.Sprintf("0x%x", number)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	for _, url := range c.URLs {
		if seen[url] {
			continue
		}
		seen[url] = true
		if c.isQuarantined(url) {
			continue
		}
		var b struct {
			Number    string `json:"number"`
			Hash      string `json:"hash"`
			Parent    string `json:"parentHash"`
			Timestamp string `json:"timestamp"`
		}
		if e := c.attempt(ctx, url, "eth_getBlockByNumber", []any{tag, false}, &b); e != nil {
			if errors.Is(e, ErrRecordingFailed) {
				return e
			}
			if ctx.Err() != nil {
				return ctx.Err()
			}
			if errors.Is(e, ErrBlockHeightMismatch) {
				return errors.New("FORK_PROVIDER_DISAGREEMENT")
			}
			if errors.Is(e, errProviderCooling) ||
				((e.Error() == "RPC_HTTP_429" || e.Error() == "RPC_HTTP_503") && c.state(url).budget.cooling(time.Now())) {
				deferred = true
				continue
			}
			return errors.New("FORK_CONFIRMATION_UNAVAILABLE")
		}
		if b.Number != tag || !SameEVMHash(b.Hash, hash) || !SameEVMHash(b.Parent, parent) ||
			(timestamp != "" && !strings.EqualFold(b.Timestamp, timestamp)) {
			return errors.New("FORK_PROVIDER_DISAGREEMENT")
		}
		confirmed++
	}
	if confirmed < 2 {
		if deferred {
			return errors.New("FORK_CONFIRMATION_UNAVAILABLE")
		}
		// Legacy diagnostic retained for compatibility. This checks distinct
		// endpoints only; provider independence requires external evidence.
		return errors.New("FORK_INDEPENDENT_PROVIDER_REQUIRED")
	}
	return nil
}

// ProviderClients returns the distinct configured endpoint count and a snapshot
// of healthy, endpoint-bound clients. A child cannot fail over to another URL.
// Distinct URLs are not a claim of independent provider ownership.
func (c *Client) ProviderClients() (int, []*Client) {
	return c.providerClients(c.URLs)
}

// ReceiptWitnessRetryAt returns the earliest time at which endpoint cooldowns
// allow a receipt read. At least two witnesses are needed when multiple
// endpoints are configured. Readers that can skip unavailable endpoints wait
// only for the minimum, including endpoints that can regain identity.
func (c *Client) ReceiptWitnessRetryAt(now time.Time, allowUnavailable bool) time.Time {
	seen := make(map[string]bool, len(c.URLs))
	var retryAt time.Time
	var cooling []time.Time
	eligible := 0
	for _, url := range c.URLs {
		if seen[url] {
			continue
		}
		seen[url] = true
		state := c.state(url)
		until := state.budget.cooldownDeadline()
		if !allowUnavailable && !c.isQuarantined(url) {
			eligible++
			if until.After(retryAt) && until.After(now) {
				retryAt = until
			}
			continue
		}
		state.mu.Lock()
		class := state.obs.LastClass
		state.mu.Unlock()
		if class == IdentityMismatch {
			continue
		}
		if until.After(now) {
			cooling = append(cooling, until)
		} else {
			eligible++
		}
	}
	missing := min(2, len(seen)) - eligible
	if missing > 0 && len(cooling) >= missing {
		slices.SortFunc(cooling, time.Time.Compare)
		if until := cooling[missing-1]; until.After(retryAt) {
			retryAt = until
		}
	}
	return retryAt
}

// ProofProvider binds a method-specific endpoint without adding a body witness.
func (c *Client) ProofProvider(url string) []*Client {
	_, clients := c.providerClients([]string{url})
	return clients
}

func (c *Client) providerClients(urls []string) (int, []*Client) {
	recorder := c.recorderState()
	for _, url := range urls {
		c.state(url)
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	seen := map[string]bool{}
	var providers []*Client
	for _, url := range urls {
		if seen[url] {
			continue
		}
		seen[url] = true
		s := c.states[url]
		s.mu.Lock()
		quarantined := s.obs.Quarantined
		s.mu.Unlock()
		if c.quarantined[url] || quarantined {
			continue
		}
		providers = append(providers, &Client{HTTP: c.HTTP, URLs: []string{url}, MaxBytes: c.MaxBytes, quarantined: map[string]bool{}, states: map[string]*providerState{url: c.states[url]}, policy: c.policy, recorder: recorder, blockHashControls: c.blockHashControls})
	}
	return len(seen), providers
}

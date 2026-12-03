package evm

import (
	"bytes"
	"context"
	"errors"
	"io"
	"net/http"
	"sync"
)

// Native pool reads retain the original RPC client's gate, retry/failover and
// live recorder. Only this scoped HTTP transport is replaced; request/response
// bodies of every attempt consume the same native session as the commitments.
func (a *Adapter) nativeStateReader(ctx context.Context, block RawBlock) (*Adapter, error) {
	if a.Chain.BlockIntegrity != ChainNativeCommitmentsV2 {
		return a, nil
	}
	session := block.nativeSession
	if session == nil || session.ctx != ctx {
		return nil, errors.New("NATIVE_NORMAL_BODY_PROOF_REQUIRED")
	}
	session.mu.Lock()
	limits, err := session.available()
	session.mu.Unlock()
	if err != nil {
		return nil, err
	}
	base := a.Client.HTTP
	transport := base.Transport
	if transport == nil {
		transport = http.DefaultTransport
	}
	httpClient := &http.Client{Transport: nativeStateBudgetTransport{base: transport, session: session}, Timeout: base.Timeout, CheckRedirect: base.CheckRedirect, Jar: base.Jar}
	copy := a.CopyWithChain(a.Chain)
	copy.Client = a.Client.CopyWithHTTP(httpClient, a.Chain.ProofRPCURL)
	copy.Client.MaxBytes = min(a.Client.MaxBytes, limits.MaxBytes)
	copy.nativeCode = &nativeBlockCode{hash: block.Hash, session: session}
	return copy, nil
}

type nativeBlockCode struct {
	hash    string
	session *nativeReadSession
	mu      sync.Mutex
	entries map[string]nativeCodeEntry
}

type nativeCodeEntry struct {
	code   []byte
	digest string
}

func (c *nativeBlockCode) at(ctx context.Context, anchor map[string]any) *nativeBlockCode {
	if c == nil || c.hash == "" || ctx != c.session.ctx || len(anchor) != 2 || anchor["blockHash"] != c.hash || anchor["requireCanonical"] != true {
		return nil
	}
	return c
}

func (c *nativeBlockCode) get(address string) nativeCodeEntry {
	if c == nil {
		return nativeCodeEntry{}
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.entries[address]
}

// Keep a private copy of code that already matched a configured SHA-256.
func (c *nativeBlockCode) remember(address, digest string, code []byte) error {
	if c == nil {
		return nil
	}
	c.mu.Lock()
	defer c.mu.Unlock()
	if c.entries[address].digest == digest {
		return nil
	}
	if err := c.session.consumeStateBytes(int64(len(code) + len(address) + len(digest) + 128)); err != nil {
		return err
	}
	if c.entries == nil {
		c.entries = make(map[string]nativeCodeEntry)
	}
	c.entries[address] = nativeCodeEntry{code: bytes.Clone(code), digest: digest}
	return nil
}

func (s *nativeReadSession) consumeStateBytes(n int64) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if n < 0 || n > int64(s.remaining) {
		s.remaining = 0
		return errors.New("NATIVE_RUNTIME_PROOF_BUDGET")
	}
	return s.consume(int(n))
}
func (s *nativeReadSession) retainPool(encoded []byte) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.consume(len(encoded) + 256)
}

type nativeStateBudgetTransport struct {
	base    http.RoundTripper
	session *nativeReadSession
}

func (t nativeStateBudgetTransport) RoundTrip(request *http.Request) (*http.Response, error) {
	if err := t.session.consumeStateBytes(request.ContentLength); err != nil {
		return nil, err
	}
	response, err := t.base.RoundTrip(request)
	if err != nil {
		return nil, err
	}
	response.Body = &nativeStateBudgetBody{ReadCloser: response.Body, session: t.session}
	return response, nil
}

type nativeStateBudgetBody struct {
	io.ReadCloser
	session *nativeReadSession
}

func (b *nativeStateBudgetBody) Read(buffer []byte) (int, error) {
	if len(buffer) == 0 {
		return 0, nil
	}
	b.session.mu.Lock()
	defer b.session.mu.Unlock()
	if b.session.rejected {
		return 0, errors.New("NATIVE_RUNTIME_SESSION_REJECTED")
	}
	if b.session.remaining <= 0 {
		return 0, errors.New("NATIVE_RUNTIME_PROOF_BUDGET")
	}
	n, err := b.ReadCloser.Read(buffer[:min(len(buffer), b.session.remaining+1)])
	if budgetErr := b.session.consume(n); budgetErr != nil {
		b.session.remaining = 0
		return n, budgetErr
	}
	return n, err
}

func (s *nativeReadSession) stateReadError(err error) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.rejected {
		return err
	}
	if s.remaining <= 0 {
		return errors.Join(errors.New("NATIVE_RUNTIME_PROOF_BUDGET"), err)
	}
	return err
}

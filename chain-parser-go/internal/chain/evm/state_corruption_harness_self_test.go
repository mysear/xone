package evm

import (
	"context"
	"errors"
	"math/big"
	"net/http"
	"testing"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/rpc"
)

func TestStateHarnessDetectsReadersThatHideCorruption(t *testing.T) {
	anchor := map[string]any{"blockHash": rsvBlockHash, "requireCanonical": true}
	r0, r1 := big.NewInt(1234567), new(big.Int).Lsh(big.NewInt(3), 100)
	good := func() stateReader {
		return stateReader{name: "v2-base",
			transport: func() http.RoundTripper { return &rsvTransport{t: t, reserve: rsvReserveReply(r0, r1, 77)} },
			read: func(ctx context.Context, client *rpc.Client) (any, error) {
				a := Adapter{Client: client, Chain: config.Chain{Key: "evm:31337"}}
				pool, _, err := a.readV2Base(ctx, rsvPoolConfig(), anchor)
				return pool, err
			},
			ignored: func(_ stateReply, c stateCorruption) string {
				if c.word == 2 {
					return "reserve timestamp is not part of the pool"
				}
				return ""
			}}
	}
	report := runStateReader(t, good(), 0)
	if report.visible == 0 || report.rejected == 0 {
		t.Fatalf("unexpected report %+v", report)
	}
	for name, breakReader := range map[string]func(*stateReader){
		"no explanation": func(s *stateReader) { s.ignored = nil },
		"stale state": func(s *stateReader) {
			read := s.read
			first, err := read(context.Background(), func() *rpc.Client {
				c := rpc.New([]string{"memory://x"}, 5e9, 1<<20)
				c.HTTP.Transport = s.transport()
				return c
			}())
			if err != nil {
				t.Fatal(err)
			}
			s.read = func(ctx context.Context, c *rpc.Client) (any, error) {
				_, err := read(ctx, c)
				if err != nil {
					return nil, err
				}
				return first, nil
			}
		},
		"panic": func(s *stateReader) {
			read := s.read
			s.read = func(ctx context.Context, c *rpc.Client) (any, error) {
				got, err := read(ctx, c)
				if err != nil {
					panic(err)
				}
				return got, nil
			}
		},
		"broken baseline": func(s *stateReader) {
			s.read = func(context.Context, *rpc.Client) (any, error) { return nil, errors.New("always") }
		},
		"wrong value": func(s *stateReader) {
			s.verify = func(stateReply, stateCorruption, any) error { return errors.New("mismatch") }
		},
	} {
		s := good()
		breakReader(&s)
		if _, err := checkStateReader(s, 0); err == nil {
			t.Fatalf("harness accepted %s", name)
		} else {
			t.Logf("%s: %.160s", name, err)
		}
	}
}

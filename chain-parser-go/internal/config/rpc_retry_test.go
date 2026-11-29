package config

import "testing"

func TestRPCReadRetryBounds(t *testing.T) {
	cfg, err := Load("../../config/config-test.yaml", "chain-parser-go")
	if err != nil {
		t.Fatal(err)
	}
	for _, tc := range []struct {
		cfg   RPCRetryConfig
		valid bool
	}{
		{RPCRetryConfig{MaxAttempts: 3, BaseBackoffMS: 1, MaxBackoffMS: 10}, true},
		{RPCRetryConfig{MaxAttempts: 3, BaseBackoffMS: 1, MaxBackoffMS: 10, AttemptTimeoutMS: 5}, true},
		{RPCRetryConfig{MaxAttempts: 0, BaseBackoffMS: 1, MaxBackoffMS: 10}, false},
		{RPCRetryConfig{MaxAttempts: 17, BaseBackoffMS: 1, MaxBackoffMS: 10}, false},
		{RPCRetryConfig{MaxAttempts: 2, MaxBackoffMS: 5}, false},
		{RPCRetryConfig{MaxAttempts: 2, BaseBackoffMS: 10, MaxBackoffMS: 5}, false},
		{RPCRetryConfig{MaxAttempts: 2, BaseBackoffMS: 1, MaxBackoffMS: cfg.Config.Journal.TimeoutMS}, false},
		{RPCRetryConfig{MaxAttempts: 2, BaseBackoffMS: 1, MaxBackoffMS: 5, AttemptTimeoutMS: cfg.Config.Journal.TimeoutMS}, false},
	} {
		cfg.Config.Chains[0].RPCRetry = &tc.cfg
		err = cfg.Config.Validate("chain-parser-go")
		if (err == nil) != tc.valid {
			t.Fatalf("%+v: %v", tc.cfg, err)
		}
	}
}

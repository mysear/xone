package config

import (
	"strings"
	"testing"
)

func TestStateControlExposesOnlySeparatePrivateTLSListener(t *testing.T) {
	api := API{Listen: "127.0.0.1:8091", AuthToken: strings.Repeat("x", 24), TLS: &APITLS{CAFile: "ca", CertFile: "cert", KeyFile: "key"}}
	for _, addr := range []string{"", "127.0.0.1:9091", "10.0.1.2:9091", "172.31.1.2:9091", "192.168.1.2:9091", "[::1]:9091", "[fd00::1]:9091"} {
		api.StateControlListen = addr
		if err := api.validateStateControl("online"); err != nil {
			t.Fatalf("private listener %q rejected: %v", addr, err)
		}
	}
	for _, addr := range []string{"localhost:9091", "127.0.0.1:8091", "127.0.0.1:0", ":9091", "0.0.0.0:9091", "8.8.8.8:9091", "100.64.0.1:9091", "[::]:9091", "[2001:db8::1]:9091", "[fe80::1]:9091"} {
		api.StateControlListen = addr
		if err := api.validateStateControl("online"); err == nil {
			t.Fatalf("unsafe listener %q accepted", addr)
		}
	}
	api.StateControlListen = "127.0.0.1:9091"
	if err := api.validateStateControl("analytics"); err == nil {
		t.Fatal("non-owner listener accepted")
	}
	for _, token := range []string{"", strings.Repeat("x", 8193), strings.Repeat("x", 24) + "\n", strings.Repeat("x", 24) + "\u00a0"} {
		bad := api
		bad.AuthToken = token
		if err := bad.validateStateControl("online"); err == nil {
			t.Fatal("unusable gRPC bearer accepted")
		}
	}
	api.TLS = nil
	if err := api.validateStateControl("online"); err == nil {
		t.Fatal("plaintext gRPC listener accepted")
	}
}

package app

import (
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"errors"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"os"
	"path/filepath"
	"testing"
	"time"

	"xone/chain-parser-go/internal/config"
	"xone/chain-parser-go/internal/service"
)

func TestParserAPIMutualTLSRequiresClientCertificateAndBearer(t *testing.T) {
	dir := t.TempDir()
	ca, caKey := apiTestCertificate(t, 1, nil, nil, 0)
	serverCert, serverKey := apiTestCertificate(t, 2, ca, caKey, x509.ExtKeyUsageServerAuth)
	clientCert, clientKey := apiTestCertificate(t, 3, ca, caKey, x509.ExtKeyUsageClientAuth)
	otherCA, otherCAKey := apiTestCertificate(t, 4, nil, nil, 0)
	otherClient, otherClientKey := apiTestCertificate(t, 5, otherCA, otherCAKey, x509.ExtKeyUsageClientAuth)
	write := func(name, kind string, data []byte) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dir, name), pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: data}), 0600); err != nil {
			t.Fatal(err)
		}
	}
	write("ca.pem", "CERTIFICATE", ca.Raw)
	write("api.pem", "CERTIFICATE", serverCert.Raw)
	keyData, err := x509.MarshalPKCS8PrivateKey(serverKey)
	if err != nil {
		t.Fatal(err)
	}
	write("api.key", "PRIVATE KEY", keyData)
	data, err := os.ReadFile("../../config/config-test.yaml")
	if err != nil {
		t.Fatal(err)
	}
	var document map[string]any
	if err := json.Unmarshal(data, &document); err != nil {
		t.Fatal(err)
	}
	api := document["api"].(map[string]any)
	const token = "parser-api-mtls-test-token-123"
	path := filepath.Join(dir, "config.yaml")
	load := func() (*config.Snapshot, error) {
		t.Helper()
		data, err := json.Marshal(document)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, data, 0600); err != nil {
			t.Fatal(err)
		}
		return config.Load(path, "chain-parser-go")
	}
	legacy, err := load()
	if err != nil || legacy.Config.API.TLS != nil {
		t.Fatalf("omitted TLS prevents development config: %v", err)
	}
	api["auth_token"] = token
	for _, invalid := range []any{
		nil,
		map[string]any{"ca_file": "ca.pem"},
		map[string]any{"ca_file": "missing.pem", "cert_file": "api.pem", "key_file": "api.key"},
	} {
		api["tls"] = invalid
		if _, err := load(); err == nil {
			t.Fatal("invalid TLS configuration accepted")
		}
	}
	api["tls"] = map[string]any{"ca_file": "ca.pem", "cert_file": "api.pem", "key_file": "api.key"}
	delete(api, "auth_token")
	if _, err := load(); err == nil || err.Error() != "API_TLS_AUTH_REQUIRED" {
		t.Fatalf("TLS configuration accepted without API bearer: %v", err)
	}
	api["auth_token"] = token
	cfg, err := load()
	if err != nil {
		t.Fatal(err)
	}
	transport, err := cfg.APIServerTLS()
	if err != nil || transport == nil || transport.MinVersion != tls.VersionTLS12 || transport.ClientAuth != tls.RequireAndVerifyClientCert {
		t.Fatalf("invalid TLS listener profile: %v", err)
	}
	cfg.Config.State.Path = t.TempDir()
	testService, err := service.New(cfg)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(testService.Close)
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	server := &http.Server{Handler: testService.Handler(), TLSConfig: transport, ErrorLog: log.New(io.Discard, "", 0)}
	done := make(chan error, 1)
	go func() { done <- serveAPI(server, listener) }()
	t.Cleanup(func() {
		_ = server.Close()
		if err := <-done; !errors.Is(err, http.ErrServerClosed) {
			t.Errorf("listener exit: %v", err)
		}
	})
	roots := x509.NewCertPool()
	roots.AddCert(ca)
	request := func(scheme, bearer string, cert *tls.Certificate, maxVersion uint16) (int, error) {
		t.Helper()
		clientTLS := &tls.Config{RootCAs: roots, MaxVersion: maxVersion}
		if cert != nil {
			clientTLS.GetClientCertificate = func(*tls.CertificateRequestInfo) (*tls.Certificate, error) {
				return cert, nil
			}
		}
		httpTransport := &http.Transport{TLSClientConfig: clientTLS}
		defer httpTransport.CloseIdleConnections()
		client := &http.Client{Transport: httpTransport, Timeout: 3 * time.Second}
		req, err := http.NewRequest(http.MethodGet, scheme+"://"+listener.Addr().String()+"/internal/config", nil)
		if err != nil {
			t.Fatal(err)
		}
		if bearer != "" {
			req.Header.Set("Authorization", "Bearer "+bearer)
		}
		response, err := client.Do(req)
		if err != nil {
			return 0, err
		}
		response.Body.Close()
		return response.StatusCode, nil
	}
	trusted := &tls.Certificate{Certificate: [][]byte{clientCert.Raw}, PrivateKey: clientKey}
	untrusted := &tls.Certificate{Certificate: [][]byte{otherClient.Raw}, PrivateKey: otherClientKey}
	if code, err := request("http", "", nil, 0); err == nil && code != http.StatusBadRequest {
		t.Fatalf("plaintext reached the API: %d", code)
	}
	for _, cert := range []*tls.Certificate{nil, untrusted} {
		if code, err := request("https", token, cert, 0); err == nil {
			t.Fatalf("client certificate requirement bypassed: %d", code)
		}
	}
	if code, err := request("https", token, trusted, tls.VersionTLS11); err == nil {
		t.Fatalf("TLS 1.1 accepted: %d", code)
	}
	if code, err := request("https", "", trusted, tls.VersionTLS12); err != nil || code != http.StatusUnauthorized {
		t.Fatalf("client certificate replaced bearer check: %d %v", code, err)
	}
	if code, err := request("https", token, trusted, tls.VersionTLS12); err != nil || code != http.StatusOK {
		t.Fatalf("mTLS API inaccessible: %d %v", code, err)
	}
}

func apiTestCertificate(t *testing.T, serial int64, parent *x509.Certificate, parentKey ed25519.PrivateKey, usage x509.ExtKeyUsage) (*x509.Certificate, ed25519.PrivateKey) {
	t.Helper()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	cert := &x509.Certificate{
		SerialNumber: big.NewInt(serial), Subject: pkix.Name{CommonName: "parser-api-test"},
		NotBefore: now.Add(-time.Minute), NotAfter: now.Add(time.Hour),
		KeyUsage: x509.KeyUsageDigitalSignature, BasicConstraintsValid: true,
	}
	if parent == nil {
		cert.IsCA = true
		cert.KeyUsage |= x509.KeyUsageCertSign
		parent, parentKey = cert, private
	} else {
		cert.ExtKeyUsage = []x509.ExtKeyUsage{usage}
		if usage == x509.ExtKeyUsageServerAuth {
			cert.IPAddresses = []net.IP{net.ParseIP("127.0.0.1")}
		}
	}
	der, err := x509.CreateCertificate(rand.Reader, cert, parent, public, parentKey)
	if err != nil {
		t.Fatal(err)
	}
	parsed, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}
	return parsed, private
}

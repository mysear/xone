package control

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"errors"
	"io"
	"math/big"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgproto3"
)

func TestPostgresEnvironmentCannotOverrideFileURI(t *testing.T) {
	for _, key := range postgresEnvironmentKeys {
		t.Setenv(key, "")
	}
	cfg, e := explicitConfig("postgresql://owner@127.0.0.1:54321/xone?sslmode=disable", "", true)
	if e != nil {
		t.Fatal(e)
	}
	if cfg.ConnConfig.Host != "127.0.0.1" || cfg.ConnConfig.Port != 54321 || cfg.ConnConfig.User != "owner" || cfg.ConnConfig.Database != "xone" || cfg.ConnConfig.Password != "" {
		t.Fatal("wrong file config")
	}
	for _, key := range []string{"PGHOST", "PGPASSWORD", "PGSERVICE", "PGPASSFILE", "PGOPTIONS"} {
		t.Setenv(key, "do-not-inherit-secret")
		_, e = explicitConfig("postgresql://owner@127.0.0.1:54321/xone?sslmode=disable", "", true)
		if e == nil || strings.Contains(e.Error(), "do-not-inherit-secret") {
			t.Fatal("environment accepted or leaked")
		}
		t.Setenv(key, "")
	}
}

func TestPostgresVerifyFullRequiresClientAuthentication(t *testing.T) {
	for _, key := range postgresEnvironmentKeys {
		t.Setenv(key, "")
	}
	dir := t.TempDir()
	public, private, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	certificate := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "local authority test"},
		DNSNames:  []string{"postgres.example"},
		NotBefore: now.Add(-time.Minute), NotAfter: now.Add(time.Hour),
		BasicConstraintsValid: true, IsCA: true, KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
	}
	der, err := x509.CreateCertificate(rand.Reader, certificate, certificate, public, private)
	if err != nil {
		t.Fatal(err)
	}
	key, err := x509.MarshalPKCS8PrivateKey(private)
	if err != nil {
		t.Fatal(err)
	}
	write := func(name, kind string, raw []byte) {
		t.Helper()
		if err := os.WriteFile(filepath.Join(dir, name), pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: raw}), 0600); err != nil {
			t.Fatal(err)
		}
	}
	write("ca.pem", "CERTIFICATE", der)
	write("client.pem", "CERTIFICATE", der)
	write("client.key", "PRIVATE KEY", key)
	const endpoint = "postgresql://owner@postgres.example:5432/xone"
	const material = "&sslrootcert=ca.pem&sslcert=client.pem&sslkey=client.key"
	uri := endpoint + "?sslmode=verify-full" + material
	cfg, err := explicitConfig(uri, dir, false)
	if err != nil {
		t.Fatal(err)
	}
	tlsConfig := cfg.ConnConfig.TLSConfig
	if tlsConfig == nil || tlsConfig.InsecureSkipVerify || tlsConfig.ServerName != "postgres.example" || len(cfg.ConnConfig.Fallbacks) != 0 {
		t.Fatal("connection did not enforce verify-full without fallback")
	}
	t.Run("client authentication precedes PostgreSQL Startup", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		dial := cfg.ConnConfig.Copy()
		if err := cfg.BeforeConnect(ctx, dial); err != nil {
			t.Fatal(err)
		}
		dial.LookupFunc = func(context.Context, string) ([]string, error) {
			return []string{"127.0.0.1", "127.0.0.2"}, nil
		}
		finished := make(chan error, 2)
		dial.DialFunc = func(_ context.Context, network, addr string) (net.Conn, error) {
			// pgx may dial the pipe's synthetic address to cancel a closed connection.
			if network != "tcp" || (addr != "127.0.0.1:5432" && addr != "127.0.0.2:5432") {
				return nil, errors.New("unhandled test address")
			}
			client, server := net.Pipe()
			mutual := addr == "127.0.0.1:5432"
			go func() {
				defer server.Close()
				deadline, _ := ctx.Deadline()
				if err := server.SetDeadline(deadline); err != nil {
					finished <- err
					return
				}
				backend := pgproto3.NewBackend(server, server)
				request, err := backend.ReceiveStartupMessage()
				if _, ok := request.(*pgproto3.SSLRequest); err != nil || !ok {
					finished <- errors.New("expected PostgreSQL SSL request")
					return
				}
				if _, err := server.Write([]byte{'S'}); err != nil {
					finished <- err
					return
				}
				serverTLS := &tls.Config{Certificates: tlsConfig.Certificates, MinVersion: tls.VersionTLS12}
				if mutual {
					serverTLS.ClientAuth = tls.RequireAndVerifyClientCert
					serverTLS.ClientCAs = tlsConfig.RootCAs
				}
				secured := tls.Server(server, serverTLS)
				if err := secured.HandshakeContext(ctx); err != nil {
					finished <- err
					return
				}
				message, err := pgproto3.NewBackend(secured, secured).ReceiveStartupMessage()
				if mutual {
					if _, ok := message.(*pgproto3.StartupMessage); err != nil || !ok {
						finished <- errors.New("expected Startup after mutual TLS")
						return
					}
				} else if !errors.Is(err, io.EOF) {
					finished <- errors.New("expected connection close before Startup on one-way TLS")
					return
				}
				finished <- nil
			}()
			return client, nil
		}
		if conn, err := pgconn.ConnectConfig(ctx, &dial.Config); err == nil || !strings.Contains(err.Error(), "CONTROL_CLIENT_CERT_NOT_REQUESTED") {
			if conn != nil {
				_ = conn.Close(ctx)
			}
			t.Fatalf("one-way fallback was not rejected: %v", err)
		}
		for range 2 {
			select {
			case err := <-finished:
				if err != nil {
					t.Fatal(err)
				}
			case <-ctx.Done():
				t.Fatal("both physical connections were not checked")
			}
		}
	})
	for _, invalid := range []string{
		endpoint + "?sslmode=disable", endpoint + "?sslmode=verify-ca" + material,
		endpoint + "?sslmode=verify-full", uri + "&sslmode=disable",
	} {
		if err := ValidateDSN(invalid, dir, false); err == nil {
			t.Fatalf("unsafe profile accepted: %s", invalid)
		}
	}
	if err := ValidateDSN(uri, dir, true); err == nil {
		t.Fatal("mTLS mixed with explicit development plaintext")
	}
	_, otherKey, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	wrong, err := x509.MarshalPKCS8PrivateKey(otherKey)
	if err != nil {
		t.Fatal(err)
	}
	write("client.key", "PRIVATE KEY", wrong)
	if err := ValidateDSN(uri, dir, false); err == nil || err.Error() != "MTLS_CLIENT_KEY_PAIR" {
		t.Fatalf("expected mismatched key rejection, got %v", err)
	}
}

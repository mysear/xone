package control

import (
	"context"
	"crypto/tls"
	"errors"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strings"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	"xone/chain-parser-go/internal/mtls"
)

// ValidateDSN checks the same explicit credentials used at startup without dialing.
func ValidateDSN(dsn, secretDirectory string, allowPlaintext bool) error {
	_, err := explicitConfig(dsn, secretDirectory, allowPlaintext)
	return err
}

func explicitConfig(dsn, secretDirectory string, allowPlaintext bool) (*pgxpool.Config, error) {
	u, e := url.Parse(dsn)
	if e != nil || (u.Scheme != "postgres" && u.Scheme != "postgresql") || u.User == nil || u.User.Username() == "" || u.Hostname() == "" || strings.Contains(u.Host, ",") || u.Port() == "" || u.Path == "" || u.Path == "/" || u.Fragment != "" {
		return nil, errors.New("CONTROL_EXPLICIT_URI_REQUIRED")
	}
	for _, key := range postgresEnvironmentKeys {
		if os.Getenv(key) != "" {
			return nil, errors.New("CONTROL_ENVIRONMENT_OVERRIDES_FORBIDDEN")
		}
	}
	q, e := url.ParseQuery(u.RawQuery)
	if e != nil {
		return nil, errors.New("CONTROL_DSN_INVALID")
	}
	for key, values := range q {
		if len(values) != 1 {
			return nil, errors.New("CONTROL_DSN_DUPLICATE_PARAMETER")
		}
		switch key {
		case "sslmode", "password", "sslrootcert", "sslcert", "sslkey":
		default:
			return nil, errors.New("CONTROL_DSN_UNSUPPORTED_PARAMETER")
		}
	}
	var transport *tls.Config
	profile := q.Get("sslmode")
	if allowPlaintext {
		if profile != "disable" || q.Has("sslrootcert") || q.Has("sslcert") || q.Has("sslkey") {
			return nil, errors.New("CONTROL_PLAINTEXT_PROFILE")
		}
	} else {
		if profile != "verify-full" || q.Get("sslrootcert") == "" || q.Get("sslcert") == "" || q.Get("sslkey") == "" {
			return nil, errors.New("CONTROL_MTLS_PROFILE_REQUIRED")
		}
		resolve := func(key string) string {
			path := q.Get(key)
			if filepath.IsAbs(path) {
				return path
			}
			return filepath.Join(secretDirectory, path)
		}
		transport, e = mtls.Load(resolve("sslrootcert"), resolve("sslcert"), resolve("sslkey"))
		if e != nil {
			return nil, e
		}
		transport.ServerName = u.Hostname()
	}
	user := u.User.Username()
	password, suppliedPassword := u.User.Password()
	if !suppliedPassword {
		password = q.Get("password")
	}
	u.User = url.UserPassword(user, password)
	q.Del("password")
	q.Del("sslrootcert")
	q.Del("sslcert")
	q.Del("sslkey")
	// Use pgx's explicit URL parser without libpq TLS defaults or file lookups.
	// The resulting config is never dialed until its verified TLS profile is set.
	q.Set("sslmode", "disable")
	q.Set("passfile", os.DevNull)
	q.Set("application_name", "xone-chain-parser-go")
	q.Set("target_session_attrs", "any")
	q.Set("connect_timeout", "3")
	u.RawQuery = q.Encode()
	cfg, e := pgxpool.ParseConfig(u.String())
	if e != nil {
		return nil, errors.New("CONTROL_DSN_INVALID")
	}
	cfg.ConnConfig.Password = password
	cfg.ConnConfig.RuntimeParams = map[string]string{"application_name": "xone-chain-parser-go"}
	cfg.ConnConfig.Fallbacks = nil
	cfg.ConnConfig.TLSConfig = transport
	if transport != nil {
		cfg.BeforeConnect = requireClientCertificate
	}
	return cfg, nil
}

// The pool passes a separate Config for each connection attempt. Complete TLS
// and require a client-certificate request before pgx sends its StartupMessage.
func requireClientCertificate(_ context.Context, cfg *pgx.ConnConfig) error {
	requested := false
	cfg.TLSConfig = cfg.TLSConfig.Clone()
	cfg.TLSConfig.GetClientCertificate = func(info *tls.CertificateRequestInfo) (*tls.Certificate, error) {
		cert := &cfg.TLSConfig.Certificates[0]
		if err := info.SupportsCertificate(cert); err != nil {
			return nil, errors.New("CONTROL_CLIENT_CERT_REJECTED")
		}
		requested = true
		return cert, nil
	}
	cfg.AfterNetConnect = func(ctx context.Context, _ *pgconn.Config, conn net.Conn) (net.Conn, error) {
		tlsConn, ok := conn.(*tls.Conn)
		if !ok {
			return conn, errors.New("CONTROL_TLS_REQUIRED")
		}
		// pgx may try several resolved addresses with this config. Its TLS
		// wrapper defers the handshake, so qualify each physical connection.
		requested = false
		if err := tlsConn.HandshakeContext(ctx); err != nil {
			return conn, err
		}
		if !requested {
			return conn, errors.New("CONTROL_CLIENT_CERT_NOT_REQUESTED")
		}
		return conn, nil
	}
	return nil
}

var postgresEnvironmentKeys = []string{"PGHOST", "PGPORT", "PGDATABASE", "PGUSER", "PGPASSWORD", "PGPASSFILE", "PGAPPNAME", "PGCONNECT_TIMEOUT", "PGSSLMODE", "PGSSLKEY", "PGSSLCERT", "PGSSLSNI", "PGSSLROOTCERT", "PGSSLPASSWORD", "PGSSLNEGOTIATION", "PGTARGETSESSIONATTRS", "PGSERVICE", "PGSERVICEFILE", "PGTZ", "PGOPTIONS", "PGMINPROTOCOLVERSION", "PGMAXPROTOCOLVERSION", "PGCHANNELBINDING", "PGREQUIREAUTH"}

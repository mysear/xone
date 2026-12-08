package config

import (
	"crypto/tls"
	"errors"
	"net"
	"net/netip"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/mtls"
)

func (k API) validateStateControl(role string) error {
	if k.StateControlListen == "" {
		return nil
	}
	if k.TLS == nil || role != "online" {
		return errors.New("STATE_CONTROL_TLS_REQUIRED")
	}
	if len(k.AuthToken) < 24 || len(k.AuthToken) > 8192 || strings.IndexFunc(k.AuthToken, func(r rune) bool {
		return r < '!' || r > '~'
	}) >= 0 {
		return errors.New("STATE_CONTROL_AUTH_REQUIRED")
	}
	host, port, err := net.SplitHostPort(k.StateControlListen)
	ip, ipErr := netip.ParseAddr(host)
	number, portErr := strconv.ParseUint(port, 10, 16)
	if err != nil || ipErr != nil || portErr != nil || number == 0 || ip.Zone() != "" || ip.Is4In6() ||
		(!ip.IsLoopback() && !ip.IsPrivate()) || k.StateControlListen == k.Listen {
		return errors.New("STATE_CONTROL_PRIVATE_LISTEN_REQUIRED")
	}
	return nil
}

func (k *APITLS) validate(token string) error {
	if k == nil {
		return nil
	}
	if strings.TrimSpace(k.CAFile) == "" || strings.TrimSpace(k.CertFile) == "" || strings.TrimSpace(k.KeyFile) == "" {
		return errors.New("API_TLS_PROFILE")
	}
	if len(strings.TrimSpace(token)) < 24 {
		return errors.New("API_TLS_AUTH_REQUIRED")
	}
	return nil
}

// APIServerTLS provides the same fail-closed transport for config preflight
// and startup. The existing internal API bearer check remains in its handler.
func (s *Snapshot) APIServerTLS() (*tls.Config, error) {
	k := s.Config.API.TLS
	if k == nil {
		return nil, nil
	}
	if err := k.validate(s.Token); err != nil {
		return nil, err
	}
	cfg, err := mtls.Load(s.Resolve(k.CAFile), s.Resolve(k.CertFile), s.Resolve(k.KeyFile))
	if err != nil {
		return nil, errors.New("API_TLS_MATERIAL")
	}
	cfg.ClientCAs = cfg.RootCAs
	cfg.RootCAs = nil
	cfg.ClientAuth = tls.RequireAndVerifyClientCert
	return cfg, nil
}

func (k Kafka) hasTLSFiles() bool {
	return k.TLSCAFile != "" || k.TLSCertFile != "" || k.TLSKeyFile != ""
}

func (k Kafka) validTransport() bool {
	switch k.SecurityProtocol {
	case "PLAINTEXT":
		return k.AllowPlaintext && !k.hasTLSFiles()
	case "SSL":
		return !k.AllowPlaintext && k.TLSCAFile != "" && k.TLSCertFile != "" && k.TLSKeyFile != ""
	default:
		return false
	}
}

// KafkaTLS checks the same transport material during config preflight and when
// consuming or producing journal records. PLAINTEXT is an explicit profile.
func (s *Snapshot) KafkaTLS() (*tls.Config, error) {
	k := s.Config.Journal.Kafka
	if !k.validTransport() {
		return nil, errors.New("KAFKA_TLS_PROFILE")
	}
	if k.SecurityProtocol == "PLAINTEXT" {
		return nil, nil
	}
	return mtls.Load(s.Resolve(k.TLSCAFile), s.Resolve(k.TLSCertFile), s.Resolve(k.TLSKeyFile))
}

package config

import (
	"crypto/tls"
	"errors"

	"xone/chain-parser-go/internal/mtls"
)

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

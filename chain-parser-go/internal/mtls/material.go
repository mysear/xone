package mtls

import (
	"bytes"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"io"
	"os"
)

const maxMaterialBytes = 1 << 20

// Load uses the configured trust roots and binds a client certificate to its
// private key. The transport sets ServerName for its actual peer.
func Load(caFile, certFile, keyFile string) (*tls.Config, error) {
	ca, err := readMaterial(caFile)
	if err != nil {
		return nil, errors.New("MTLS_CA_FILE")
	}
	roots := x509.NewCertPool()
	for rest := bytes.TrimSpace(ca); len(rest) != 0; rest = bytes.TrimSpace(rest) {
		block, next := pem.Decode(rest)
		if block == nil || block.Type != "CERTIFICATE" {
			return nil, errors.New("MTLS_CA_CERTIFICATE")
		}
		cert, err := x509.ParseCertificate(block.Bytes)
		if err != nil {
			return nil, errors.New("MTLS_CA_CERTIFICATE")
		}
		roots.AddCert(cert)
		rest = next
	}
	if len(bytes.TrimSpace(ca)) == 0 {
		return nil, errors.New("MTLS_CA_CERTIFICATE")
	}
	cert, err := readMaterial(certFile)
	if err != nil {
		return nil, errors.New("MTLS_CLIENT_CERT_FILE")
	}
	key, err := readMaterial(keyFile)
	if err != nil {
		return nil, errors.New("MTLS_CLIENT_KEY_FILE")
	}
	pair, err := tls.X509KeyPair(cert, key)
	if err != nil {
		return nil, errors.New("MTLS_CLIENT_KEY_PAIR")
	}
	for _, encoded := range pair.Certificate {
		if _, err := x509.ParseCertificate(encoded); err != nil {
			return nil, errors.New("MTLS_CLIENT_CERTIFICATE")
		}
	}
	return &tls.Config{RootCAs: roots, Certificates: []tls.Certificate{pair}, MinVersion: tls.VersionTLS12}, nil
}

func readMaterial(path string) ([]byte, error) {
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() > maxMaterialBytes {
		return nil, errors.New("MTLS_FILE")
	}
	file, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	data, err := io.ReadAll(io.LimitReader(file, maxMaterialBytes+1))
	if err != nil || len(data) > maxMaterialBytes {
		return nil, errors.New("MTLS_FILE")
	}
	return data, nil
}

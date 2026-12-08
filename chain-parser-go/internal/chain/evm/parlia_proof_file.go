package evm

import (
	"errors"
	"io"
	"os"
)

func ReadParliaProof(path string) ([]byte, error) {
	return readParliaArtifact(path, MaxParliaProofBytes)
}

func readParliaArtifact(path string, maxBytes int64) ([]byte, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() || info.Size() == 0 || info.Size() > maxBytes {
		return nil, errors.New("PARLIA_PROOF_FILE")
	}
	file, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !os.SameFile(info, opened) {
		return nil, errors.New("PARLIA_PROOF_FILE")
	}
	data, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
	if err != nil || len(data) == 0 || int64(len(data)) > maxBytes {
		return nil, errors.New("PARLIA_PROOF_FILE")
	}
	return data, nil
}

package evm

import (
	"errors"
	"io"
	"os"
)

func ReadParliaProof(path string) ([]byte, error) {
	info, err := os.Lstat(path)
	if err != nil {
		return nil, err
	}
	if !info.Mode().IsRegular() || info.Size() == 0 || info.Size() > MaxParliaProofBytes {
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
	data, err := io.ReadAll(io.LimitReader(file, MaxParliaProofBytes+1))
	if err != nil || len(data) == 0 || len(data) > MaxParliaProofBytes {
		return nil, errors.New("PARLIA_PROOF_FILE")
	}
	return data, nil
}

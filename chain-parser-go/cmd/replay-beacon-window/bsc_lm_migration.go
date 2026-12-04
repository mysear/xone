package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"

	"xone/chain-parser-go/internal/chain/evm"
)

func replayBscLmMigration(ctx context.Context, path string) error {
	const maxBytes = 4 << 20
	const pool = "0x36696169c63e42cd08ce11f5deebbcebae652050"
	const poolCode = "0xd7248234db5666b9ac33c1a14bfc68453197ce8708dae5c1306467a43f5da4d8"
	const slot = "0x0000000000000000000000000000000000000000000000000000000000010008"
	expected := [...]struct {
		height        uint64
		hash, pointer string
	}{
		{29238255, "0x316e991529944e52844cae54875aec3394195f72627b24f827f28a280955d623", "0x841382c950a9d3b369520ddba38faa84a2aba24f"},
		{29238256, "0x0d672da7b0ce2e296d9c4ad9e61104eb13a75a18bf7be25c8903b5f063b62f1a", "0x4d67dc640f5327d0e1c7c6537ed8542aaf46cf99"},
	}
	file, err := os.Open(path)
	if err != nil {
		return err
	}
	defer file.Close()
	raw, err := io.ReadAll(io.LimitReader(file, maxBytes+1))
	if err != nil {
		return err
	}
	if len(raw) > maxBytes {
		return errors.New("REPLAY_BSC_LM_MIGRATION_BUDGET")
	}
	var rows []struct {
		Header json.RawMessage `json:"header"`
		Proof  json.RawMessage `json:"proof"`
	}
	decoder := json.NewDecoder(bytes.NewReader(raw))
	decoder.DisallowUnknownFields()
	if err = decoder.Decode(&rows); err != nil || len(rows) != len(expected) ||
		decoder.Decode(new(any)) != io.EOF {
		return errors.New("REPLAY_BSC_LM_MIGRATION_INPUT")
	}
	type verifiedRow struct {
		Height    uint64 `json:"height"`
		BlockHash string `json:"block_hash"`
		StateRoot string `json:"state_root"`
		LMPool    string `json:"lm_pool"`
	}
	verified := make([]verifiedRow, 0, len(rows))
	for i, row := range rows {
		expect := expected[i]
		header, err := evm.VerifyChainHeaderJSON(ctx, "evm:56", row.Header)
		if err != nil {
			return fmt.Errorf("BSC header at %d: %w", expect.height, err)
		}
		if header.Block.Number != fmt.Sprintf("0x%x", expect.height) ||
			header.Block.Hash != expect.hash ||
			(i > 0 && header.Block.ParentHash != expected[i-1].hash) {
			return errors.New("REPLAY_BSC_LM_MIGRATION_HEADER")
		}
		anchor := evm.ExecutionStateAnchor{
			AccountEncodingID: "ethereum-account-rlp/v1",
			Height:            expect.height, BlockHash: expect.hash, StateRoot: header.StateRoot,
			SettlingHeight: expect.height, SettlingHash: expect.hash,
			Authority: "pinned-bsc-execution-header-state-root",
		}
		account, err := evm.VerifyExecutionAccountProof(ctx, anchor, row.Proof, maxBytes/2)
		if err != nil {
			return fmt.Errorf("BSC account proof at %d: %w", expect.height, err)
		}
		if !account.Exists || account.Address != pool || account.CodeHash != poolCode ||
			len(account.StorageValues) != 1 || account.StorageValues[slot] != expect.pointer {
			return errors.New("REPLAY_BSC_LM_MIGRATION_POINTER")
		}
		verified = append(verified, verifiedRow{expect.height, expect.hash, header.StateRoot, expect.pointer})
	}
	digest := sha256.Sum256(raw)
	return json.NewEncoder(os.Stdout).Encode(map[string]any{
		"scope": "PINNED_BSC_LM_MIGRATION_STATE_ROOTS", "pool": pool,
		"storage_slot": slot, "input_sha256": hex.EncodeToString(digest[:]), "rows": verified,
	})
}

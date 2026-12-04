package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
)

type tridentFixtureEnvironment struct {
	ChainID               uint64        `json:"chain_id"`
	Fork                  string        `json:"fork"`
	BlockNumber           uint64        `json:"block_number"`
	BlockHash             string        `json:"block_hash"`
	ParentHash            string        `json:"parent_hash"`
	Timestamp             uint64        `json:"timestamp"`
	Coinbase              string        `json:"coinbase"`
	GasLimit              uint64        `json:"gas_limit"`
	BaseFee               domain.Amount `json:"base_fee"`
	PrevRandao            string        `json:"prevrandao"`
	ExcessBlobGas         *uint64       `json:"excess_blob_gas,omitempty"`
	ParentBeaconBlockRoot string        `json:"parent_beacon_block_root,omitempty"`
}

type tridentFixtureTemplate struct {
	Environment    tridentFixtureEnvironment      `json:"execution_environment"`
	Caller         string                         `json:"caller"`
	Executor       domain.TridentContractIdentity `json:"executor"`
	GasLimit       uint64                         `json:"gas_limit"`
	GasPrice       domain.Amount                  `json:"gas_price"`
	MaxPriorityFee *domain.Amount                 `json:"max_priority_fee_per_gas,omitempty"`
}

func exportTridentFixture(evidence tridentEvidence, templatePath, output string) error {
	var template tridentFixtureTemplate
	if evidence.ReplayAccounts == nil || len(evidence.ReplayAccounts.Accounts) == 0 ||
		!evidenceBlockHash(evidence.ReplayAccounts.StateRoot) ||
		evidence.Pool.TridentConstantProduct == nil || readTridentInput(templatePath, &template) != nil {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_INPUT")
	}
	block, env := evidence.Block, template.Environment
	if block.Number == ^uint64(0) || block.TimestampMS%1000 != 0 ||
		env.BlockNumber != block.Number+1 || env.ParentHash != block.Hash || env.BlockHash == block.Hash ||
		!evidenceBlockHash(env.BlockHash) || !evidenceBlockHash(env.PrevRandao) ||
		env.Fork != "cancun" || env.ExcessBlobGas == nil ||
		env.Timestamp < block.TimestampMS/1000 || strconv.FormatUint(env.ChainID, 10) != strings.TrimPrefix(block.ChainKey, "evm:") ||
		domain.ValidateEVMAddress(env.Coinbase) != nil || domain.ValidateEVMAddress(template.Caller) != nil ||
		template.Caller == domain.SingletonZeroAddress || template.GasLimit == 0 || template.GasLimit > env.GasLimit ||
		domain.ValidateEVMIdentity(template.Executor.Address, template.Executor.CodeSHA256) != nil {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_ENVIRONMENT")
	}
	baseFee, err := domain.ParseAmount(string(env.BaseFee))
	if err != nil {
		return err
	}
	gasPrice, err := domain.ParseAmount(string(template.GasPrice))
	if err != nil || gasPrice.Big().Cmp(baseFee.Big()) < 0 {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_FEE")
	}
	if template.MaxPriorityFee != nil {
		priority, err := domain.ParseAmount(string(*template.MaxPriorityFee))
		if err != nil || priority.Big().Cmp(gasPrice.Big()) > 0 {
			return errors.New("EVIDENCE_TRIDENT_FIXTURE_FEE")
		}
	}
	accounts := make(map[string]evm.TridentReplayAccount)
	for _, account := range evidence.ReplayAccounts.Accounts {
		accounts[account.Address] = account
	}
	caller, ok := accounts[template.Caller]
	if !ok || !caller.Exists || caller.Code != "0x" {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_CALLER")
	}
	if _, ok := accounts[env.Coinbase]; !ok {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_COINBASE")
	}
	const beaconRoots = "0x000f3df6d732807ef1319fb7b8bb8522d0beac02"
	beacon, hasBeacon := accounts[beaconRoots]
	if env.ParentBeaconBlockRoot != "" {
		if !hasBeacon || !evidenceBlockHash(env.ParentBeaconBlockRoot) {
			return errors.New("EVIDENCE_TRIDENT_FIXTURE_BEACON")
		}
		if beacon.Code != "0x" {
			index := env.Timestamp % 8191
			for _, slot := range []uint64{index, index + 8191} {
				if fixtureStorage(beacon, fmt.Sprintf("0x%064x", slot)) == "" {
					return errors.New("EVIDENCE_TRIDENT_FIXTURE_BEACON")
				}
			}
		}
	} else if beacon.Exists {
		return errors.New("EVIDENCE_TRIDENT_FIXTURE_BEACON")
	}
	state := evidence.Pool.TridentConstantProduct
	dependencies := []domain.TridentContractIdentity{
		template.Executor, state.Factory, state.MasterDeployer, state.BentoBox,
		{Address: evidence.Pool.PoolID, CodeSHA256: state.PoolCodeSHA256},
		{Address: evidence.Pool.Token0, CodeSHA256: state.Tokens[0].TokenCodeSHA256},
		{Address: evidence.Pool.Token1, CodeSHA256: state.Tokens[1].TokenCodeSHA256},
	}
	for i, token := range state.Tokens {
		if token.Implementation != nil {
			dependencies = append(dependencies, *token.Implementation)
			address := [2]string{evidence.Pool.Token0, evidence.Pool.Token1}[i]
			expected := "0x" + strings.Repeat("0", 24) + strings.TrimPrefix(token.Implementation.Address, "0x")
			if fixtureStorage(accounts[address], domain.TridentPolygonUSDCEImplementationSlot) != expected {
				return errors.New("EVIDENCE_TRIDENT_FIXTURE_PROXY_STATE")
			}
		}
	}
	for _, dependency := range dependencies {
		account, ok := accounts[dependency.Address]
		code, err := hex.DecodeString(strings.TrimPrefix(account.Code, "0x"))
		if !ok || !account.Exists || err != nil || len(code) == 0 ||
			fmt.Sprintf("%x", sha256.Sum256(code)) != dependency.CodeSHA256 {
			return errors.New("EVIDENCE_TRIDENT_FIXTURE_CODE_DEPENDENCY")
		}
	}
	blockHashes := []map[string]any{{"number": block.Number, "hash": block.Hash}}
	if block.Number > 0 {
		blockHashes = append(blockHashes, map[string]any{"number": block.Number - 1, "hash": block.ParentHash})
	}
	transaction := map[string]any{
		"chain_id": env.ChainID, "nonce": caller.Nonce, "gas_limit": template.GasLimit, "gas_price": gasPrice,
	}
	if template.MaxPriorityFee != nil {
		transaction["max_priority_fee_per_gas"] = *template.MaxPriorityFee
	}
	raw, err := json.MarshalIndent(map[string]any{
		"schema_version": 1, "transaction_context": transaction,
		"fixture": map[string]any{
			"schema_version": 1, "accounts": evidence.ReplayAccounts.Accounts,
			"execution_environment": env, "block_hashes": blockHashes,
			"state_anchor": map[string]any{
				"chain_key": block.ChainKey, "block_number": block.Number, "block_hash": block.Hash,
				"parent_hash": block.ParentHash, "timestamp": block.TimestampMS / 1000, "genesis_hash": evidence.GenesisHash,
				"state_root": evidence.ReplayAccounts.StateRoot,
			},
		},
	}, "", "  ")
	if err != nil {
		return err
	}
	return writeNew(output, append(raw, '\n'))
}

func fixtureStorage(account evm.TridentReplayAccount, slot string) string {
	for _, entry := range account.Storage {
		if entry.Slot == slot {
			return entry.Value
		}
	}
	return ""
}

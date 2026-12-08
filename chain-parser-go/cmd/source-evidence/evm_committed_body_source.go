package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"io"
	"os"
	"strings"
	"time"

	"xone/chain-parser-go/internal/chain/evm"
	"xone/chain-parser-go/internal/domain"
	"xone/chain-parser-go/internal/journal"
	"xone/chain-parser-go/internal/service"
)

type committedEVMBodySourceReport struct {
	Version    int                     `json:"version"`
	Scope      string                  `json:"scope"`
	Reference  domain.SnapshotRef      `json:"reference"`
	UnitSHA256 string                  `json:"unit_sha256"`
	UnitKind   string                  `json:"unit_kind"`
	Source     evm.NativeRPCBodySource `json:"source"`
}

func runCommittedEVMBodySource(args []string) error {
	if len(args) == 0 || args[0] == "" {
		return errors.New("EVIDENCE_EVM_BODY_SOURCE_ARGUMENTS")
	}
	flags := flag.NewFlagSet("--verify-committed-evm-body-source", flag.ContinueOnError)
	flags.SetOutput(io.Discard)
	receiptHash := flags.String("expected-receipt-sha256", "", "independently pinned owner receipt SHA-256")
	unitPath := flags.String("unit", "", "canonical Kafka JournalUnit protobuf")
	unitHash := flags.String("expected-unit-sha256", "", "independently pinned JournalUnit SHA-256")
	if flags.Parse(args[1:]) != nil || flags.NArg() != 0 || *unitPath == "" ||
		!checkpointHex(*receiptHash, 32) || !checkpointHex(*unitHash, 32) {
		return errors.New("EVIDENCE_EVM_BODY_SOURCE_ARGUMENTS")
	}
	receipt, err := readParliaOwnerInput(args[0], 64<<20)
	if err != nil || !sourceEvidenceDigestMatches(receipt, *receiptHash) {
		return errors.New("EVIDENCE_EVM_BODY_SOURCE_RECEIPT_PIN")
	}
	unit, err := readParliaOwnerInput(*unitPath, 64<<20)
	if err != nil {
		return errors.New("EVIDENCE_EVM_BODY_SOURCE_UNIT_PIN")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	report, err := verifyCommittedEVMBodySource(ctx, receipt, unit, *unitHash)
	if err != nil {
		return err
	}
	return json.NewEncoder(os.Stdout).Encode(report)
}

func sourceEvidenceDigestMatches(raw []byte, expected string) bool {
	hash := sha256.Sum256(raw)
	return hex.EncodeToString(hash[:]) == expected
}

func verifyCommittedEVMBodySource(ctx context.Context, receipt, rawUnit []byte, unitHash string) (committedEVMBodySourceReport, error) {
	var out committedEVMBodySourceReport
	if !sourceEvidenceDigestMatches(rawUnit, unitHash) {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_UNIT_PIN")
	}
	var observation service.EVMCommittedBodySourceReceipt
	if !decodeEvidenceJSON(receipt, &observation) || observation.Version != 1 ||
		observation.Scope != service.EVMCommittedBodySourceScope || observation.UnitSHA256 != unitHash || observation.Source.Validate() != nil {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_RECEIPT")
	}
	// Match the literal owner encoder. Duplicate keys or alternate encodings
	// cannot change which metadata a separate reader associates with a pin.
	canonicalReceipt, err := json.Marshal(observation)
	if err != nil || !bytes.Equal(canonicalReceipt, receipt) {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_RECEIPT_CANONICAL")
	}
	unit, err := journal.DecodeUnit(rawUnit)
	if err != nil {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_UNIT")
	}
	ref := unit.Snapshot.Reference
	if !strings.HasPrefix(ref.Block.ChainKey, "evm:") || ref.OwnerService != "chain-parser-go" ||
		unit.Snapshot.Validate("chain-parser-go", ref.OwnerAssignmentVersion) != nil || ref.Block.TimestampMS == 0 ||
		(unit.Kind != "ONLINE_BASELINE_COMMIT" && unit.Kind != "BLOCK_COMMIT") ||
		ref != observation.Reference || unit.Kind != observation.UnitKind {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_UNIT_IDENTITY")
	}
	canonical, err := journal.EncodeUnit(unit)
	if err != nil || !bytes.Equal(canonical, rawUnit) {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_UNIT_CANONICAL")
	}
	if !sourceEvidenceDigestMatches(observation.RPCBody, observation.Source.RPCBodySHA256) {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_RPC_PIN")
	}
	scope, err := evm.VerifyNativeRPCBodySource(ctx, observation.RPCBody, ref.Block)
	if err != nil || scope != observation.Source.BodyCoverageScope {
		return out, errors.New("EVIDENCE_EVM_BODY_SOURCE_RPC_VERIFICATION")
	}
	return committedEVMBodySourceReport{
		Version: observation.Version, Scope: observation.Scope, Reference: ref,
		UnitSHA256: unitHash, UnitKind: unit.Kind, Source: observation.Source,
	}, nil
}

package evm

import (
	"bytes"
	"compress/zlib"
	"context"
	"encoding/binary"
	"encoding/json"
	"fmt"
	"math/big"
	"strings"
	"testing"

	"github.com/ethereum/go-ethereum/common"
	"github.com/ethereum/go-ethereum/core/types"
	"github.com/ethereum/go-ethereum/crypto"
	"github.com/ethereum/go-ethereum/crypto/kzg4844"
	"github.com/ethereum/go-ethereum/rlp"
	"github.com/ethereum/go-ethereum/trie"
	"github.com/holiman/uint256"
)

func stateExtremeOPAttribute(value uint64) []byte {
	b := make([]byte, 32)
	binary.BigEndian.PutUint64(b[24:], value)
	return b
}

func stateExtremeOriginDeposit(i int, timestamp uint64) []byte {
	var l1Hash common.Hash
	for j := range l1Hash {
		l1Hash[j] = byte(i + j)
	}
	sequence := uint64(i)
	data := make([]byte, 260)
	copy(data[:4], common.FromHex("0x015d8eb9"))
	copy(data[4:36], stateExtremeOPAttribute(uint64(100+i)))
	copy(data[36:68], stateExtremeOPAttribute(timestamp-1))
	copy(data[68:100], stateExtremeOPAttribute(uint64(200+i)))
	copy(data[100:132], l1Hash[:])
	copy(data[132:164], stateExtremeOPAttribute(sequence))
	for off := 164; off < len(data); off += 32 {
		copy(data[off:], stateExtremeOPAttribute(uint64(off)))
	}
	hash := opL1InfoSourceHash(l1Hash, sequence)
	wire := opDepositWire{SourceHash: hash, From: common.HexToAddress("0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001"), To: common.HexToAddress("0x4200000000000000000000000000000000000015").Bytes(), Mint: new(big.Int), Value: new(big.Int), Gas: 1_000_000, System: false, Data: data}
	raw, err := rlp.EncodeToBytes(wire)
	if err != nil {
		panic(err)
	}
	return append([]byte{0x7e}, raw...)
}

func TestStateExtremeOPOrigin(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		timestamp := uint64(1_700_000_000 + i)
		got, origin, err := parseOPOrigin(stateExtremeOriginDeposit(i, timestamp), timestamp)
		if err != nil || got.Gas != 1_000_000 || got.From != common.HexToAddress("0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001") || origin.Number != uint64(100+i) || origin.Sequence != uint64(i) || origin.Timestamp != timestamp-1 {
			t.Fatalf("sample=%d origin=%#v deposit=%#v err=%v", i, origin, got, err)
		}
		legal++
	}
	for i := 0; i < 400; i++ {
		timestamp := uint64(1_700_000_000 + i)
		base := stateExtremeOriginDeposit(i, timestamp)
		bad := append([]byte(nil), base...)
		// Mutate one ABI word at a time. Each base is a valid independent sample.
		switch i % 5 {
		case 0:
			deposit, _ := decodeOPDeposit(base)
			deposit.Data[4] = 1
			encoded, _ := rlp.EncodeToBytes(deposit)
			bad = append([]byte{0x7e}, encoded...)
		case 1:
			deposit, _ := decodeOPDeposit(base)
			deposit.Gas++
			encoded, _ := rlp.EncodeToBytes(deposit)
			bad = append([]byte{0x7e}, encoded...)
		case 2:
			deposit, _ := decodeOPDeposit(base)
			deposit.SourceHash[0] ^= 1
			encoded, _ := rlp.EncodeToBytes(deposit)
			bad = append([]byte{0x7e}, encoded...)
		case 3:
			deposit, _ := decodeOPDeposit(base)
			deposit.Data[0] ^= 1
			encoded, _ := rlp.EncodeToBytes(deposit)
			bad = append([]byte{0x7e}, encoded...)
		default:
			bad = bad[:len(bad)-1]
		}
		if _, _, err := parseOPOrigin(bad, timestamp); err == nil {
			t.Fatalf("sample=%d accepted malformed OP origin", i)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("OP origin legal=%d invalid=%d", legal, invalid)
	}
	t.Logf("OP origin legal=%d invalid=%d", legal, invalid)
}

func stateExtremeChannelBlob(payload []byte) *kzg4844.Blob {
	packed := make([]byte, 1024*127)
	packed[0] = 0
	packed[1] = byte(len(payload) >> 16)
	packed[2] = byte(len(payload) >> 8)
	packed[3] = byte(len(payload))
	copy(packed[4:], payload)
	var blob kzg4844.Blob
	for off := 0; off < len(packed); off += 127 {
		bo := (off / 127) * 128
		chunk := packed[off : off+127]
		copy(blob[bo+1:bo+32], chunk[:31])
		blob[bo] = chunk[31] & 0x3f
		copy(blob[bo+33:bo+64], chunk[32:63])
		blob[bo+32] = ((chunk[31] >> 2) & 0x30) | (chunk[63] & 0x0f)
		copy(blob[bo+65:bo+96], chunk[64:95])
		blob[bo+64] = chunk[95] & 0x3f
		blob[bo+96] = ((chunk[63] >> 4) & 0x0f) | ((chunk[95] >> 2) & 0x30)
		copy(blob[bo+97:bo+128], chunk[96:])
	}
	return &blob
}

func stateExtremeChannelPayload(id byte, seq uint16, end byte, compressed []byte) []byte {
	p := make([]byte, 24+len(compressed))
	p[0] = 0
	for i := 0; i < 16; i++ {
		p[1+i] = id
	}
	binary.BigEndian.PutUint16(p[17:19], seq)
	binary.BigEndian.PutUint32(p[19:23], uint32(len(compressed)))
	p[23+len(compressed)] = end
	copy(p[23:23+len(compressed)], compressed)
	return p
}

func stateExtremeCompressedBatch() []byte {
	var compressed bytes.Buffer
	z := zlib.NewWriter(&compressed)
	batch, _ := rlp.EncodeToBytes([]byte{1, 2})
	_, _ = z.Write(batch)
	_ = z.Close()
	return compressed.Bytes()
}

func TestStateExtremeOPChannel(t *testing.T) {
	legal, invalid := 0, 0
	for i := 0; i < 120; i++ {
		compressed := stateExtremeCompressedBatch()
		payload := stateExtremeChannelPayload(byte(i), 0, 1, compressed)
		blob := stateExtremeChannelBlob(payload)
		decoded, unpackErr := unpackOPBlob(blob)
		if unpackErr != nil || !bytes.Equal(decoded, payload) {
			diff := -1
			for j := range decoded {
				if decoded[j] != payload[j] {
					diff = j
					break
				}
			}
			t.Fatalf("sample=%d unpack err=%v equal=%t diff=%d gotlen=%d wantlen=%d got=%x want=%x", i, unpackErr, bytes.Equal(decoded, payload), diff, len(decoded), len(payload), decoded, payload)
		}
		out, err := decodeOPChannel(context.Background(), []*kzg4844.Blob{blob}, nil)
		if err != nil || out == nil || out.Frames != 1 || out.Compression != "zlib" || out.DecodedBytes == 0 {
			t.Fatalf("sample=%d channel out=%#v err=%v", i, out, err)
		}
		legal++
	}
	seen := map[string]struct{}{}
	for i := 0; i < 400; i++ {
		compressed := stateExtremeCompressedBatch()
		// Start from the same admitted frame (sequence zero) for every case,
		// then change exactly one field so the rejection has a single cause.
		payload := stateExtremeChannelPayload(byte(i), 0, 1, compressed)
		switch i % 5 {
		case 0:
			payload[18] = 1 // sequence 0 -> 1
		case 1:
			payload[19] ^= 1
		case 2:
			payload[23+len(compressed)] = 0
		case 3:
			payload[23] ^= 0xff
		default:
			payload = payload[:len(payload)-1]
		}
		seen[string(payload)] = struct{}{}
		if _, err := decodeOPChannel(context.Background(), []*kzg4844.Blob{stateExtremeChannelBlob(payload)}, nil); err == nil {
			t.Fatalf("sample=%d accepted malformed channel", i)
		}
		invalid++
	}
	if legal < 100 || invalid < 400 {
		t.Fatalf("OP channel legal=%d invalid=%d", legal, invalid)
	}
	if len(seen) < 400 {
		t.Fatalf("OP channel unique invalid=%d", len(seen))
	}
	t.Logf("OP channel legal=%d invalid=%d unique=%d", legal, invalid, len(seen))
}

func TestStateExtremeEthereumBlockMalformed(t *testing.T) {
	seen := map[string]struct{}{}
	for i := 0; i < 400; i++ {
		var raw json.RawMessage
		switch i % 4 {
		case 0:
			raw = json.RawMessage(fmt.Sprintf(`{"number":"0xzz%d"}`, i))
		case 1:
			raw = json.RawMessage(fmt.Sprintf(`{"number":"0x1","hash":"0x%x"}`, i))
		case 2:
			raw = json.RawMessage(fmt.Sprintf(`{"number":"0x1","hash":"0x","transactions":%d}`, i))
		default:
			raw = json.RawMessage(fmt.Sprintf(`{"number":"0x1","hash":"0x00","transactions":[],"timestamp":"0x%x"}`, i))
		}
		seen[string(raw)] = struct{}{}
		func() {
			defer func() {
				if r := recover(); r != nil {
					t.Fatalf("panic input=%s: %v", raw, r)
				}
			}()
			if _, err := decodeEthereumBlock(context.Background(), "latest", raw, 1<<20); err == nil {
				t.Fatalf("accepted malformed block %s", raw)
			}
		}()
	}
	if len(seen) < 400 {
		t.Fatalf("malformed block dedup=%d", len(seen))
	}
}

func stateExtremeEthereumBlockJSON(i int) json.RawMessage {
	number := uint64(20_000_000 + i)
	// This vector deliberately contains every transaction envelope supported by
	// the pinned geth version.  The same signed transactions are used to derive
	// the authenticated transaction root, so a legal sample exercises the full
	// decoder rather than an empty-body shortcut.
	key, err := crypto.HexToECDSA("4f3edf983ac636a65a842ce7c78d9aa6962f5b5f6f7c4a8c8f6f5a1d7b2c3e4f")
	if err != nil {
		panic(err)
	}
	to := common.HexToAddress("0x1000000000000000000000000000000000000001")
	u := func(v int64) *uint256.Int { return uint256.MustFromBig(big.NewInt(v)) }
	signer := types.LatestSignerForChainID(big.NewInt(1))
	txs := make([]*types.Transaction, 0, 20)
	from := crypto.PubkeyToAddress(key.PublicKey)
	for n := 0; n < 20; n++ {
		var base *types.Transaction
		switch n % 5 {
		case 0:
			base = types.NewTx(&types.LegacyTx{Nonce: uint64(n), To: &to, Gas: 21000, GasPrice: big.NewInt(2), Value: big.NewInt(int64(n + 3))})
		case 1:
			base = types.NewTx(&types.AccessListTx{ChainID: big.NewInt(1), Nonce: uint64(n), To: &to, Gas: 21000, GasPrice: big.NewInt(2), Value: big.NewInt(int64(n + 3)), AccessList: types.AccessList{{Address: to, StorageKeys: []common.Hash{}}}})
		case 2:
			base = types.NewTx(&types.DynamicFeeTx{ChainID: big.NewInt(1), Nonce: uint64(n), To: &to, Gas: 21000, GasTipCap: big.NewInt(1), GasFeeCap: big.NewInt(3), Value: big.NewInt(int64(n + 3))})
		case 3:
			h := common.Hash{0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, byte(n), 1}
			base = types.NewTx(&types.BlobTx{ChainID: u(1), Nonce: uint64(n), To: to, Gas: 21000, GasTipCap: u(1), GasFeeCap: u(3), BlobFeeCap: u(2), Value: u(int64(n + 3)), BlobHashes: []common.Hash{h}})
		default:
			auth, e := types.SignSetCode(key, types.SetCodeAuthorization{ChainID: *u(1), Address: to, Nonce: uint64(n)})
			if e != nil {
				panic(e)
			}
			base = types.NewTx(&types.SetCodeTx{ChainID: u(1), Nonce: uint64(n), To: to, Gas: 21000, GasTipCap: u(1), GasFeeCap: u(3), Value: u(int64(n + 3)), AuthList: []types.SetCodeAuthorization{auth}})
		}
		tx, e := types.SignTx(base, signer, key)
		if e != nil {
			panic(e)
		}
		txs = append(txs, tx)
	}
	encodedTxs := make([]map[string]any, len(txs))
	for j, tx := range txs {
		var row map[string]any
		b, e := tx.MarshalJSON()
		if e != nil {
			panic(e)
		}
		if e = json.Unmarshal(b, &row); e != nil {
			panic(e)
		}
		row["blockNumber"] = fmt.Sprintf("0x%x", number)
		row["blockIndex"] = fmt.Sprintf("0x%x", j)
		row["transactionIndex"] = fmt.Sprintf("0x%x", j)
		row["blockHash"] = ""
		row["from"] = from.Hex()
		encodedTxs[j] = row
	}
	header := &types.Header{
		ParentHash: common.HexToHash(fmt.Sprintf("0x%064x", i+1)),
		UncleHash:  types.EmptyUncleHash,
		Coinbase:   common.Address{},
		Root:       common.HexToHash(fmt.Sprintf("0x%064x", i+2)),
		TxHash:     types.DeriveSha(types.Transactions(txs), trie.NewStackTrie(nil)),
		Bloom:      types.Bloom{},
		Difficulty: big.NewInt(0),
		Number:     new(big.Int).SetUint64(number),
		GasLimit:   30_000_000,
		GasUsed:    uint64(len(txs) * 21000),
		Time:       uint64(1_800_000_000 + i),
		Extra:      []byte{},
		BaseFee:    big.NewInt(1),
	}
	withdrawals := types.Withdrawals{{Index: 1, Validator: 2, Address: to, Amount: 3}}
	withdrawalsRoot := types.DeriveSha(withdrawals, trie.NewStackTrie(nil))
	header.WithdrawalsHash = &withdrawalsRoot
	blobGas := uint64(0)
	for _, tx := range txs {
		blobGas += tx.BlobGas()
	}
	header.BlobGasUsed = &blobGas
	excess := uint64(0)
	header.ExcessBlobGas = &excess
	parentBeacon := common.HexToHash(fmt.Sprintf("0x%064x", i+99))
	header.ParentBeaconRoot = &parentBeacon
	receipts := make(types.Receipts, len(txs))
	for j := range receipts {
		receipts[j] = &types.Receipt{Type: txs[j].Type(), Status: 1, CumulativeGasUsed: uint64((j + 1) * 21000), Logs: []*types.Log{}}
		receipts[j].Bloom = types.CreateBloom(receipts[j])
	}
	receiptRoot := types.DeriveSha(receipts, trie.NewStackTrie(nil))
	header.ReceiptHash = receiptRoot
	// Osaka adds a mandatory requests root. An empty requests list has the
	// canonical empty trie root and lets the vector include set-code envelopes.
	requests := types.EmptyRootHash
	header.RequestsHash = &requests
	b, _ := json.Marshal(header)
	var body map[string]any
	_ = json.Unmarshal(b, &body)
	body["number"] = fmt.Sprintf("0x%x", number)
	body["hash"] = header.Hash().Hex()
	body["parentHash"] = header.ParentHash.Hex()
	body["timestamp"] = fmt.Sprintf("0x%x", header.Time)
	body["receiptsRoot"] = header.ReceiptHash.Hex()
	for _, row := range encodedTxs {
		row["blockHash"] = header.Hash().Hex()
	}
	body["transactions"] = encodedTxs
	body["withdrawals"] = []any{map[string]any{"index": "0x1", "validatorIndex": "0x2", "address": to.Hex(), "amount": "0x3"}}
	raw, _ := json.Marshal(body)
	return raw
}

func TestStateExtremeEthereumBlockLegal(t *testing.T) {
	legal := 0
	for i := 0; i < 120; i++ {
		raw := stateExtremeEthereumBlockJSON(i)
		number := uint64(20_000_000 + i)
		got, err := decodeEthereumBlock(context.Background(), fmt.Sprintf("0x%x", number), raw, 1<<20)
		if err != nil || got.Number != fmt.Sprintf("0x%x", number) || got.Hash == "" || got.ParentHash == "" || got.Timestamp != fmt.Sprintf("0x%x", 1_800_000_000+i) || len(got.Transactions) != 20 || got.ReceiptsRoot == "" {
			t.Fatalf("sample=%d block=%#v err=%v raw=%s", i, got, err, raw)
		}
		legal++
	}
	if legal < 100 {
		t.Fatalf("legal block samples=%d", legal)
	}
	t.Logf("ethereum block legal=%d", legal)
}

func TestStateExtremeEthereumBlockFieldMutations(t *testing.T) {
	seen := map[string]struct{}{}
	fields := []string{"parentHash", "timestamp", "receiptsRoot", "gasUsed", "logsBloom", "transactions", "number", "hash", "stateRoot", "baseFeePerGas"}
	for i := 0; i < 400; i++ {
		var body map[string]any
		if err := json.Unmarshal(stateExtremeEthereumBlockJSON(i), &body); err != nil {
			t.Fatal(err)
		}
		field := fields[i%len(fields)]
		switch field {
		case "transactions":
			body[field] = []any{fmt.Sprintf("0x%x", i)}
		case "hash", "parentHash", "receiptsRoot", "stateRoot":
			body[field] = fmt.Sprintf("0x%064x", i+1000)
		default:
			body[field] = fmt.Sprintf("0x%x", i+1000)
		}
		raw, _ := json.Marshal(body)
		tag, _ := body["number"].(string)
		seen[string(raw)] = struct{}{}
		func() {
			defer func() {
				if r := recover(); r != nil {
					t.Fatalf("field=%s sample=%d panic=%v", field, i, r)
				}
			}()
			if _, err := decodeEthereumBlock(context.Background(), tag, raw, 1<<20); err == nil {
				t.Fatalf("field=%s sample=%d accepted mutation", field, i)
			}
		}()
	}
	if len(seen) < 400 {
		t.Fatalf("block mutation unique=%d", len(seen))
	}
	t.Logf("ethereum block field mutations=%d", len(seen))
}

func TestStateExtremeReceiptRoot(t *testing.T) {
	legal := 0
	for i := 0; i < 120; i++ {
		hash := fmt.Sprintf("0x%064x", i+1)
		blockHash := new(big.Int).Lsh(big.NewInt(1), uint(200))
		blockHash.Add(blockHash, big.NewInt(int64(i)))
		block := RawBlock{Hash: fmt.Sprintf("0x%064x", blockHash), Transactions: []string{hash}}
		receipts := []Receipt{{BlockHash: block.Hash, TxHash: hash, TxIndex: "0x0", Logs: []Log{}}}
		sealReceiptTestFixture(&block, receipts)
		if err := VerifyReceiptRoot(context.Background(), block, receipts); err != nil {
			t.Fatalf("sample=%d receipt root err=%v", i, err)
		}
		legal++
	}
	seen := map[string]struct{}{}
	for i := 0; i < 400; i++ {
		hash := fmt.Sprintf("0x%064x", i+1)
		blockHash := new(big.Int).Lsh(big.NewInt(1), uint(200))
		blockHash.Add(blockHash, big.NewInt(int64(i)))
		block := RawBlock{Hash: fmt.Sprintf("0x%064x", blockHash), Transactions: []string{hash}}
		receipts := []Receipt{{BlockHash: block.Hash, TxHash: hash, TxIndex: "0x0", Logs: []Log{}}}
		sealReceiptTestFixture(&block, receipts)
		switch i % 4 {
		case 0:
			receipts[0].Status = "0x0"
		case 1:
			receipts[0].CumulativeGasUsed = "0x0"
		case 2:
			receipts[0].LogsBloom = "0x00"
		default:
			receipts[0].TxIndex = "0x1"
		}
		key := fmt.Sprintf("%s|%s|%s|%s|%s", block.Hash, receipts[0].Status, receipts[0].CumulativeGasUsed, receipts[0].LogsBloom, receipts[0].TxIndex)
		seen[key] = struct{}{}
		if err := VerifyReceiptRoot(context.Background(), block, receipts); err == nil {
			t.Fatalf("sample=%d accepted malformed receipt", i)
		}
	}
	if legal < 100 || len(seen) < 400 {
		t.Fatalf("receipt legal=%d unique-invalid=%d", legal, len(seen))
	}
	t.Logf("receipt root legal=%d invalid=%d", legal, len(seen))
}

func TestStateExtremeReceiptRootMultiTransaction(t *testing.T) {
	legal := 0
	for i := 0; i < 120; i++ {
		n := i%20 + 1
		block := RawBlock{Hash: fmt.Sprintf("0x%064x", i+0x900), Transactions: make([]string, n)}
		receipts := make([]Receipt, n)
		for j := 0; j < n; j++ {
			h := fmt.Sprintf("0x%064x", i*32+j+1)
			block.Transactions[j] = h
			receipts[j] = Receipt{BlockHash: block.Hash, TxHash: h, TxIndex: fmt.Sprintf("0x%x", j), Logs: []Log{{BlockHash: block.Hash, TxHash: h, TxIndex: fmt.Sprintf("0x%x", j), Index: fmt.Sprintf("0x%x", j), Address: fmt.Sprintf("0x%040x", j+1), Data: fmt.Sprintf("0x%02x", j), Topics: []string{fmt.Sprintf("0x%064x", j+11)}}}}
		}
		sealReceiptTestFixture(&block, receipts)
		if err := VerifyReceiptRoot(context.Background(), block, receipts); err != nil {
			t.Fatalf("legal sample=%d n=%d: %v", i, n, err)
		}
		legal++
	}
	if legal < 100 {
		t.Fatalf("legal multi-receipt samples=%d", legal)
	}
	seen := map[string]struct{}{}
	for i := 0; i < 400; i++ {
		n := i%20 + 1
		block := RawBlock{Hash: fmt.Sprintf("0x%064x", i+0x1900), Transactions: make([]string, n)}
		receipts := make([]Receipt, n)
		for j := 0; j < n; j++ {
			h := fmt.Sprintf("0x%064x", i*32+j+1)
			block.Transactions[j] = h
			receipts[j] = Receipt{BlockHash: block.Hash, TxHash: h, TxIndex: fmt.Sprintf("0x%x", j), Logs: []Log{{BlockHash: block.Hash, TxHash: h, TxIndex: fmt.Sprintf("0x%x", j), Index: fmt.Sprintf("0x%x", j), Address: fmt.Sprintf("0x%040x", j+1), Data: fmt.Sprintf("0x%02x", j), Topics: []string{fmt.Sprintf("0x%064x", j+11)}}}}
		}
		sealReceiptTestFixture(&block, receipts)
		at := i % n
		switch i % 6 {
		case 0:
			receipts[at].Status = "0x0"
		case 1:
			receipts[at].CumulativeGasUsed = fmt.Sprintf("0x%x", (at+1)*21000+1)
		case 2:
			receipts[at].LogsBloom = "0x" + strings.Repeat("00", 256)
		case 3:
			receipts[at].Logs[0].Index = fmt.Sprintf("0x%x", at+1)
		case 4:
			receipts[at].Logs[0].Data = "0xdeadbeef"
		default:
			receipts[at].TxIndex = "0x" + fmt.Sprintf("%x", at+1)
		}
		key, _ := json.Marshal(receipts)
		seen[string(key)] = struct{}{}
		if err := VerifyReceiptRoot(context.Background(), block, receipts); err == nil {
			t.Fatalf("accepted receipt mutation sample=%d field=%d", i, i%6)
		}
	}
	if len(seen) < 400 {
		t.Fatalf("unique receipt mutations=%d", len(seen))
	}
	t.Logf("multi receipt legal=%d invalid=%d unique=%d", legal, len(seen), len(seen))
}

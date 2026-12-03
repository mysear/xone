package evm

import (
	"crypto/sha256"
	"encoding/hex"
	"errors"

	"github.com/ethereum/go-ethereum/common"
)

type pinnedTokenProxy struct {
	codeSHA, slot   string
	implementations map[string]string
}

// Pin the historical proxy runtimes and reviewed implementation generations.
// The pointer is proven at the selected block because these tokens can upgrade.
var avalancheBalanceProxies = map[string]pinnedTokenProxy{
	"0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e": {
		codeSHA: "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b",
		slot:    "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3",
		implementations: map[string]string{
			"0xa3fa3d254bf6af295b5b22cc6730b04144314890": "9626ec2b89d40e38b61b83b02bb7e1fae360a6f714cae2f9f8256e7c0ec7273a",
			"0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6": "95d3a9f8c3a69eb15b2ed15821608f8da86dbb0300e3df90833ee1313f11d4d1",
		},
	},
	"0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7": {
		codeSHA: "f493237b9d26fcb9d47fc3685d30e1e17c8302b5d84071394e77642cfa14cfcb",
		slot:    "0x360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc",
		implementations: map[string]string{
			"0xba2a995bd4ab9e605454ccef88169352cd5f75a6": "5506ae021c4f4b3ed2329d8f1c9ebdb93e3cfffeed75f3ae617cf89839af2f70",
		},
	},
}

const baseUSDCAddress = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913"

// FiatTokenV2_2 was active at the retained Base Slipstream USDC/WETH bank.
var baseUSDCProxy = pinnedTokenProxy{
	codeSHA: "98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607",
	slot:    "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3",
	implementations: map[string]string{
		"0x2ce6311ddae708829bc0784c967b7d77d19fd779": "dcb3b7ca28662970d0a7cdad420e529fb837d7bf8a246b1a680c20e153db79e8",
	},
}

func (batch *accountProofBatch) avalancheTokenDelegate(reader *Adapter, token string, code []byte, slots map[common.Hash]common.Hash) (*committedViewDelegate, error) {
	proxy, ok := avalancheBalanceProxies[token]
	if !ok {
		return nil, nil
	}
	return batch.readPinnedTokenDelegate(reader, token, code, slots, proxy)
}

func (batch *accountProofBatch) readPinnedTokenDelegate(reader *Adapter, token string, code []byte, slots map[common.Hash]common.Hash, proxy pinnedTokenProxy) (*committedViewDelegate, error) {
	digest := sha256.Sum256(code)
	if hex.EncodeToString(digest[:]) != proxy.codeSHA {
		return nil, errors.New("STATE_VIEW_TOKEN_PROXY_CODE")
	}
	account, err := batch.read(token, []string{proxy.slot})
	if err != nil {
		return nil, err
	}
	value, err := account.StorageValue(proxy.slot)
	if err != nil {
		return nil, err
	}
	word := common.HexToHash(value)
	address := "0x" + hex.EncodeToString(word[12:])
	expectedSHA := proxy.implementations[address]
	if expectedSHA == "" || word != common.HexToHash(address) {
		return nil, errors.New("STATE_VIEW_TOKEN_IMPLEMENTATION")
	}
	implementation, err := batch.read(address, nil)
	if err != nil {
		return nil, err
	}
	if !implementation.Account.Exists {
		return nil, errors.New("STATE_VIEW_TOKEN_IMPLEMENTATION")
	}
	runtime, err := batch.readProvenViewCode(reader, address, implementation.Account.CodeHash)
	if err != nil {
		return nil, err
	}
	observedSHA := sha256.Sum256(runtime)
	if hex.EncodeToString(observedSHA[:]) != expectedSHA {
		return nil, errors.New("STATE_VIEW_TOKEN_IMPLEMENTATION_CODE")
	}
	slots[common.HexToHash(proxy.slot)] = word
	return &committedViewDelegate{address: common.HexToAddress(address), code: runtime}, nil
}

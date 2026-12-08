package rpc

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"errors"
)

type BlockHashControlPurpose string

const (
	HistoricalBalanceControl BlockHashControlPurpose = "historical-balance"
	CurrentStateControl      BlockHashControlPurpose = "current-state"
	CatalogMethodsControl    BlockHashControlPurpose = "catalog-methods"
)

// BlockHashControlRequest identifies why an endpoint is about to receive a
// deliberately unknown block hash, and the scope of its positive read.
type BlockHashControlRequest struct {
	Chain      string                  `json:"chain"`
	Purpose    BlockHashControlPurpose `json:"purpose"`
	AnchorHash string                  `json:"anchor_hash"`
	Target     string                  `json:"target"`
}

type BlockHashControlSource func(ctx context.Context, endpoint string, scope BlockHashControlRequest) ([32]byte, error)

// SetBlockHashControls attaches a control source before serving requests.
// The normal Parser constructs its clients without a replacement source.
func (c *Client) SetBlockHashControls(source BlockHashControlSource) {
	c.blockHashControls = source
}

func (c *Client) BlockHashControl(ctx context.Context, scope BlockHashControlRequest) (string, error) {
	var value [32]byte
	if c.blockHashControls == nil {
		if _, err := rand.Read(value[:]); err != nil {
			return "", err
		}
	} else {
		var endpoint string
		if len(c.URLs) == 1 {
			endpoint = c.URLs[0]
		}
		var err error
		value, err = c.blockHashControls(ctx, endpoint, scope)
		if err != nil {
			if errors.Is(err, context.Canceled) || errors.Is(err, context.DeadlineExceeded) {
				return "", err
			}
			return "", errors.Join(ErrRecordingFailed, err)
		}
	}
	return "0x" + hex.EncodeToString(value[:]), nil
}

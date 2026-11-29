package domain

import (
	"encoding/hex"
	"errors"
	"math/big"
	"strings"
)

const CurveNGErc4626Adapter = "curve-stableswap-ng/3332cd44-erc4626-1"
const CurveNGOracleAdapter = "curve-stableswap-ng/3332cd44-oracle-1"
const CurveNGRebasingAdapter = "curve-stableswap-ng/3332cd44-rebasing-1"
const CurveNGStLinkAdapter = "curve-stableswap-ng/3332cd44-stlink-1"
const CurveNGStLinkToken = "0xb8b295df2cd735b15be5eb419517aa626fc43cd5"
const CurveNGStLinkProxySHA256 = "3cc5e539eb61133fec38655ae3f55d8e1f944fce2cbc02e151972cf9c9880545"

type CurveNGStLinkShares struct {
	TokenIndex  uint32 `json:"token_index"`
	PoolShares  Amount `json:"pool_shares"`
	TotalShares Amount `json:"total_shares"`
	TotalStaked Amount `json:"total_staked"`
}

type CurveNGOracleRate struct {
	TokenIndex         uint32 `json:"token_index"`
	Provider           string `json:"provider"`
	ProviderCodeSHA256 string `json:"provider_code_sha256"`
	Selector           string `json:"selector"`
	TokenDecimals      uint32 `json:"token_decimals"`
	ObservedRate       Amount `json:"observed_rate"`
}

func (r CurveNGOracleRate) ValidSource(pool string) bool {
	if ValidateEVMIdentity(r.Provider, r.ProviderCodeSHA256) != nil || r.Provider == pool || r.Provider == "0x"+strings.Repeat("0", 40) || len(r.Selector) != 10 || !strings.HasPrefix(r.Selector, "0x") || r.Selector != strings.ToLower(r.Selector) {
		return false
	}
	_, err := hex.DecodeString(r.Selector[2:])
	return err == nil
}

func (r CurveNGOracleRate) Scaling() (Amount, error) {
	if r.TokenDecimals > 18 {
		return "", errors.New("CURVE_NG_ORACLE_DECIMALS")
	}
	observed, err := ParseAmount(string(r.ObservedRate))
	if err != nil {
		return "", err
	}
	product := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(36-r.TokenDecimals)), nil)
	product.Mul(product, observed.Big())
	if product.Sign() == 0 || product.BitLen() > 256 {
		return "", errors.New("CURVE_NG_ORACLE_RATE")
	}
	return Amount(product.Quo(product, big.NewInt(1_000_000_000_000_000_000)).String()), nil
}

type CurveNGErc4626Rate struct {
	TokenIndex           uint32 `json:"token_index"`
	UnderlyingToken      string `json:"underlying_token"`
	UnderlyingCodeSHA256 string `json:"underlying_code_sha256"`
	ShareDecimals        uint32 `json:"share_decimals"`
	UnderlyingDecimals   uint32 `json:"underlying_decimals"`
	ConvertedAssets      Amount `json:"converted_assets"`
}

func (r CurveNGErc4626Rate) Scaling() (Amount, error) {
	if r.ShareDecimals > 18 || r.UnderlyingDecimals > 18 {
		return "", errors.New("CURVE_NG_ERC4626_DECIMALS")
	}
	assets, err := ParseAmount(string(r.ConvertedAssets))
	if err != nil {
		return "", err
	}
	scale := new(big.Int).Exp(big.NewInt(10), big.NewInt(int64(54-r.ShareDecimals-r.UnderlyingDecimals)), nil)
	scale.Mul(scale, assets.Big())
	if scale.BitLen() > 256 || scale.Sign() == 0 {
		return "", errors.New("CURVE_NG_ERC4626_RATE")
	}
	scale.Quo(scale, big.NewInt(1_000_000_000_000_000_000))
	return Amount(scale.String()), nil
}

// CurveNGState retains effective-to-storage accounting and both oracle packs.
type CurveNGState struct {
	StoredBalances       []Amount             `json:"stored_balances"`
	AdminBalances        []Amount             `json:"admin_balances"`
	LastPricesPacked     []Amount             `json:"last_prices_packed"`
	LastDPacked          Amount               `json:"last_d_packed"`
	MALastTime           Amount               `json:"ma_last_time"`
	MAExpTime            uint64               `json:"ma_exp_time"`
	DMaTime              uint64               `json:"d_ma_time"`
	Timestamp            uint64               `json:"timestamp"`
	BlockNumber          uint64               `json:"block_number"`
	BlockHash            string               `json:"block_hash"`
	OffpegFeeMultiplier  Amount               `json:"offpeg_fee_multiplier"`
	Erc4626Rates         []CurveNGErc4626Rate `json:"erc4626_rates,omitempty"`
	OracleRates          []CurveNGOracleRate  `json:"oracle_rates,omitempty"`
	RebasingTokenIndices []uint32             `json:"rebasing_token_indices,omitempty"`
	LiveBalances         []Amount             `json:"live_balances,omitempty"`
	StLinkShares         *CurveNGStLinkShares `json:"stlink_shares,omitempty"`
}

func (p Pool) validateCurveNG() error {
	s := p.MultiAsset
	if s == nil || s.CurveNG == nil {
		return errors.New("CURVE_NG_STATE_REQUIRED")
	}
	g := s.CurveNG
	n := len(s.Assets)
	if n < 2 || n > 8 || len(s.Weights) != 0 || s.Vault != "" || s.VaultCodeSHA256 != "" || s.PoolID != "" || len(g.StoredBalances) != n || len(g.AdminBalances) != n || len(g.LastPricesPacked) != n-1 || g.MAExpTime == 0 || g.DMaTime == 0 || g.Timestamp == 0 || g.Timestamp > ^uint64(0)/1000 || !strings.HasPrefix(g.BlockHash, "0x") || len(g.BlockHash) != 66 || !validDigest(g.BlockHash[2:]) || strings.Trim(g.BlockHash[2:], "0") == "" {
		return errors.New("CURVE_NG_PARAMETERS")
	}
	stlink := p.AdapterVersion == CurveNGStLinkAdapter
	rebasing := p.AdapterVersion == CurveNGRebasingAdapter || stlink
	if stlink != (g.StLinkShares != nil) {
		return errors.New("CURVE_NG_STLINK_PROFILE")
	}
	if rebasing != (len(g.RebasingTokenIndices) > 0) || (rebasing && len(g.LiveBalances) != n) || (!rebasing && len(g.LiveBalances) != 0) {
		return errors.New("CURVE_NG_REBASE_PROFILE")
	}
	if (!rebasing && (p.AdapterVersion == CurveNGOracleAdapter) != (len(g.OracleRates) > 0)) || len(g.OracleRates)+len(g.Erc4626Rates)+len(g.RebasingTokenIndices) > n {
		return errors.New("CURVE_NG_ORACLE_PROFILE")
	}
	if !rebasing && p.AdapterVersion != CurveNGOracleAdapter && (p.AdapterVersion == CurveNGErc4626Adapter) != (len(g.Erc4626Rates) > 0) {
		return errors.New("CURVE_NG_ERC4626_PROFILE")
	}
	var dynamic [8]bool
	for i, index := range g.RebasingTokenIndices {
		if index >= uint32(n) || (i > 0 && g.RebasingTokenIndices[i-1] >= index) {
			return errors.New("CURVE_NG_REBASE_INDEX")
		}
		dynamic[index] = true
	}
	if stlink {
		shares := g.StLinkShares
		i := shares.TokenIndex
		if p.ChainKey != "evm:1" || i >= uint32(n) || !dynamic[i] || s.Assets[i].Token != CurveNGStLinkToken || s.Assets[i].CodeSHA256 != CurveNGStLinkProxySHA256 {
			return errors.New("CURVE_NG_STLINK_IDENTITY")
		}
		poolShares, poolErr := ParseAmount(string(shares.PoolShares))
		totalShares, totalErr := ParseAmount(string(shares.TotalShares))
		staked, stakeErr := ParseAmount(string(shares.TotalStaked))
		if poolErr != nil || totalErr != nil || stakeErr != nil || totalShares == "0" || staked == "0" || poolShares.Big().Cmp(totalShares.Big()) > 0 {
			return errors.New("CURVE_NG_STLINK_SHARES")
		}
		balance := new(big.Int).Mul(poolShares.Big(), staked.Big())
		if balance.BitLen() > 256 {
			return errors.New("CURVE_NG_STLINK_SHARES")
		}
		balance.Quo(balance, totalShares.Big())
		if balance.Cmp(big.NewInt(100)) < 0 {
			balance.SetUint64(0)
		}
		if Amount(balance.String()) != g.LiveBalances[i] {
			return errors.New("CURVE_NG_STLINK_BALANCE")
		}
	}
	for i, rate := range g.Erc4626Rates {
		if rate.TokenIndex >= uint32(n) || dynamic[rate.TokenIndex] || (i > 0 && g.Erc4626Rates[i-1].TokenIndex >= rate.TokenIndex) ||
			ValidateEVMIdentity(rate.UnderlyingToken, rate.UnderlyingCodeSHA256) != nil ||
			rate.UnderlyingToken == "0x"+strings.Repeat("0", 40) || rate.UnderlyingToken == p.PoolID ||
			rate.UnderlyingToken == s.Assets[rate.TokenIndex].Token {
			return errors.New("CURVE_NG_ERC4626_IDENTITY")
		}
		expected, err := rate.Scaling()
		if err != nil || expected != s.Assets[rate.TokenIndex].Scaling {
			return errors.New("CURVE_NG_ERC4626_RATE")
		}
		dynamic[rate.TokenIndex] = true
	}
	for i, rate := range g.OracleRates {
		if rate.TokenIndex >= uint32(n) || dynamic[rate.TokenIndex] || (i > 0 && g.OracleRates[i-1].TokenIndex >= rate.TokenIndex) || !rate.ValidSource(p.PoolID) {
			return errors.New("CURVE_NG_ORACLE_IDENTITY")
		}
		expected, err := rate.Scaling()
		if err != nil || expected != s.Assets[rate.TokenIndex].Scaling {
			return errors.New("CURVE_NG_ORACLE_RATE")
		}
	}
	amp, e := ParseAmount(string(s.Amplification))
	if e != nil || amp.Big().Cmp(big.NewInt(100)) < 0 || amp.Big().Cmp(big.NewInt(100000000)) >= 0 || p.FeeNumerator > 5000000000 || s.AdminFee != 5000000000 {
		return errors.New("CURVE_NG_FEE_OR_AMP")
	}
	offpeg, e := ParseAmount(string(g.OffpegFeeMultiplier))
	if e != nil {
		return e
	}
	product := new(big.Int).Mul(offpeg.Big(), new(big.Int).SetUint64(p.FeeNumerator))
	if product.BitLen() > 256 || product.Cmp(new(big.Int).Mul(big.NewInt(5000000000), big.NewInt(10000000000))) > 0 {
		return errors.New("CURVE_NG_OFFPEG_FEE")
	}
	for i := range s.Assets {
		stored, e := ParseAmount(string(g.StoredBalances[i]))
		if e != nil {
			return e
		}
		admin, e := ParseAmount(string(g.AdminBalances[i]))
		if e != nil {
			return e
		}
		expected := new(big.Int).Add(s.Assets[i].Balance.Big(), admin.Big())
		if rebasing {
			stored, e = ParseAmount(string(g.LiveBalances[i]))
			if e != nil {
				return e
			}
		}
		if expected.BitLen() > 256 || stored.Big().Cmp(expected) != 0 {
			return errors.New("CURVE_NG_BALANCE_ACCOUNTING")
		}
	}
	limit := new(big.Int).Lsh(big.NewInt(1), 128)
	mask := new(big.Int).Sub(new(big.Int).Set(limit), big.NewInt(1))
	unpack := func(a Amount) (*big.Int, *big.Int, error) {
		v, e := ParseAmount(string(a))
		if e != nil {
			return nil, nil, e
		}
		return new(big.Int).And(v.Big(), mask), new(big.Int).Rsh(v.Big(), 128), nil
	}
	for _, a := range g.LastPricesPacked {
		spot, ema, e := unpack(a)
		if e != nil {
			return e
		}
		cap := big.NewInt(2000000000000000000)
		if spot.Cmp(cap) > 0 || ema.Cmp(cap) > 0 {
			return errors.New("CURVE_NG_ORACLE_PRICE")
		}
	}
	if _, _, e = unpack(g.LastDPacked); e != nil {
		return e
	}
	a, b, e := unpack(g.MALastTime)
	if e != nil {
		return e
	}
	now := new(big.Int).SetUint64(g.Timestamp)
	if a.Cmp(now) > 0 || b.Cmp(now) > 0 {
		return errors.New("CURVE_NG_ORACLE_TIME")
	}
	return nil
}

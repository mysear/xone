package config

import (
	"errors"
	"net"
	"net/url"
	"strconv"
	"strings"
	"unicode"
)

const MaxEVMHistoryRPCSources = 8

func (c Config) validateEVMHistoryRPC(expected string) error {
	configured := c.History.EVMRPCURLs
	if len(configured) == 0 {
		return nil
	}
	invalid := errors.New("CONFIG_EVM_HISTORY_RPC_URLS")
	if expected != "chain-parser-go" || c.Service.Role != "online" || c.Service.Mode != "rpc" || len(configured) > len(c.Chains) {
		return invalid
	}
	matched := 0
	for _, chain := range c.Chains {
		endpoints, ok := configured[chain.Key]
		if !ok {
			continue
		}
		if !strings.HasPrefix(chain.Key, "evm:") || chain.Owner != expected || len(endpoints) < 2 || len(endpoints) > MaxEVMHistoryRPCSources {
			return invalid
		}
		used := make(map[string]bool, len(chain.RPCURLs)+len(endpoints)+1)
		for _, endpoint := range chain.RPCURLs {
			used[historyRPCOrigin(endpoint)] = true
		}
		if chain.ProofRPCURL != "" {
			used[historyRPCOrigin(chain.ProofRPCURL)] = true
		}
		for _, endpoint := range endpoints {
			origin := historyRPCOrigin(endpoint)
			if origin == "" || used[origin] {
				return invalid
			}
			used[origin] = true
		}
		matched++
	}
	if matched != len(configured) {
		return invalid
	}
	return nil
}

func historyRPCOrigin(endpoint string) string {
	if len(endpoint) > 4096 || strings.IndexFunc(endpoint, unicode.IsSpace) >= 0 {
		return ""
	}
	u, err := url.Parse(endpoint)
	if err != nil || u.Hostname() == "" || (u.Scheme != "http" && u.Scheme != "https") || u.User != nil || u.Fragment != "" {
		return ""
	}
	host := strings.TrimSuffix(strings.ToLower(u.Hostname()), ".")
	if host == "" {
		return ""
	}
	if ip := net.ParseIP(host); ip != nil {
		host = ip.String()
	}
	port := u.Port()
	if port == "" {
		if u.Scheme == "https" {
			port = "443"
		} else {
			port = "80"
		}
	} else {
		n, err := strconv.ParseUint(port, 10, 16)
		if err != nil || n == 0 {
			return ""
		}
		port = strconv.FormatUint(n, 10)
	}
	return net.JoinHostPort(host, port)
}

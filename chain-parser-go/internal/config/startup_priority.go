package config

import "xone/chain-parser-go/internal/domain"

// StartupPriority is only a scheduling hint. A listed pool need not have
// been discovered yet and still requires normal current-state admission.
type StartupPriority struct {
	CoreTokens  []string `json:"core_tokens,omitempty"`
	Protocols   []string `json:"protocols,omitempty"`
	RecentPools []string `json:"recent_pools,omitempty"`
}

// Reject nulls and case aliases before encoding/json can merge them.
func validPriorityFields(value any) bool {
	fields, ok := value.(map[string]any)
	if !ok || len(fields) == 0 {
		return false
	}
	for key, list := range fields {
		if list == nil || (key != "core_tokens" && key != "protocols" && key != "recent_pools") {
			return false
		}
	}
	return true
}

func (p StartupPriority) valid() bool {
	address := func(id string) bool {
		return id != domain.SingletonZeroAddress && domain.ValidateEVMAddress(id) == nil
	}
	protocol := func(name string) bool {
		profile, ok := domain.Protocol(name)
		return ok && profile.Family != "rayclmm" && profile.Family != "raydium" && profile.Family != "orca"
	}
	pool := func(id string) bool {
		return address(id) || domain.ValidSingletonHistoryPoolID(id)
	}
	return (p.CoreTokens != nil || p.Protocols != nil || p.RecentPools != nil) &&
		validPriorityList(p.CoreTokens, address) && validPriorityList(p.Protocols, protocol) &&
		validPriorityList(p.RecentPools, pool)
}

func validPriorityList(list []string, valid func(string) bool) bool {
	if list == nil {
		return true
	}
	if len(list) == 0 || len(list) > 1024 {
		return false
	}
	seen := make(map[string]bool, len(list))
	for _, item := range list {
		if seen[item] || !valid(item) {
			return false
		}
		seen[item] = true
	}
	return true
}

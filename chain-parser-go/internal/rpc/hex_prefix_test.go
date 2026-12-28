package rpc

import "testing"

func TestParseNodeHexQuantityRequiresLowercasePrefix(t *testing.T) {
	for _, tc := range []struct {
		name  string
		input string
		ok    bool
	}{
		{name: "valid", input: "0x1", ok: true},
		{name: "missing", input: "1"},
		{name: "uppercase marker", input: "0X1"},
		{name: "empty", input: "0x"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, ok := parseNodeHexQuantity(tc.input)
			if ok != tc.ok || tc.ok && got.Int64() != 1 {
				t.Fatalf("parseNodeHexQuantity(%q) = %v, %v", tc.input, got, ok)
			}
		})
	}
}

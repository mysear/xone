package evm

import (
	"testing"
)

func TestDecodeNodeHexRequiresLowercasePrefix(t *testing.T) {
	for _, tc := range []struct {
		name  string
		input string
		ok    bool
	}{
		{name: "valid", input: "0xAa01", ok: true},
		{name: "missing", input: "Aa01"},
		{name: "uppercase marker", input: "0Xaa01"},
		{name: "odd data", input: "0xabc"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, err := decodeNodeHex(tc.input)
			if tc.ok {
				if err != nil || len(got) != 2 {
					t.Fatalf("decodeNodeHex(%q) = %x, %v", tc.input, got, err)
				}
				return
			}
			if err == nil {
				t.Fatalf("decodeNodeHex(%q) accepted malformed data", tc.input)
			}
		})
	}
}

func TestParseNodeHexQuantityRequiresLowercasePrefix(t *testing.T) {
	for _, tc := range []struct {
		name  string
		input string
		ok    bool
	}{
		{name: "valid", input: "0x2a", ok: true},
		{name: "missing", input: "2a"},
		{name: "uppercase marker", input: "0X2a"},
		{name: "empty", input: "0x"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			got, ok := parseNodeHexQuantity(tc.input)
			if ok != tc.ok || tc.ok && got.Int64() != 42 {
				t.Fatalf("parseNodeHexQuantity(%q) = %v, %v", tc.input, got, ok)
			}
		})
	}
}

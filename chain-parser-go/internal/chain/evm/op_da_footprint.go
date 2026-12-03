package evm

func opEstimatedDABytes(encoded []byte) uint64 {
	compressed := opFastLZLength(encoded)
	scaled := uint64(836_500) * compressed
	return (max(scaled, 142_585_600) - 42_585_600) / 1_000_000
}

// FastLZ length calculation adapted from op-geth core/types/rollup_cost.go,
// commit 79e9d244748a1201fe686ca8a882b5fe7e173348.
// Copyright 2022 The go-ethereum Authors. SPDX-License-Identifier: LGPL-3.0-or-later
func opFastLZLength(input []byte) uint64 {
	var table [8192]int
	read := func(index int) uint32 {
		return uint32(input[index]) | uint32(input[index+1])<<8 | uint32(input[index+2])<<16
	}
	hash := func(value uint32) uint32 {
		return ((2_654_435_769 * value) >> 19) & 8191
	}
	literalSize := func(count int) uint64 {
		return uint64(count + (count+31)/32)
	}
	limit := len(input) - 13
	var size uint64
	anchor := 0
	for cursor := 2; cursor < limit; {
		var reference int
		for {
			value := read(cursor)
			slot := hash(value)
			reference = table[slot]
			table[slot] = cursor
			if cursor >= limit {
				break
			}
			distance := cursor - reference
			cursor++
			if distance <= 8191 && value == read(reference) {
				break
			}
		}
		if cursor >= limit {
			break
		}
		cursor--
		size += literalSize(cursor - anchor)
		length := 0
		for end := limit + 6 - cursor; length < end; {
			a, b := input[reference+3+length], input[cursor+3+length]
			length++ // The encoded match length includes the mismatching byte.
			if a != b {
				break
			}
		}
		match := length - 1
		size += 3 * uint64(match/262)
		if match%262 >= 6 {
			size += 3
		} else {
			size += 2
		}
		cursor += length
		for i := 0; i < 2; i++ {
			table[hash(read(cursor))] = cursor
			cursor++
		}
		anchor = cursor
	}
	return size + literalSize(len(input)-anchor)
}

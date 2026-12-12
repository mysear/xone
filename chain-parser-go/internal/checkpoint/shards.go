package checkpoint

import (
	"fmt"
	"strings"
)

// The local protobuf stays contiguous. The pinned manifest lists remote parts
// in byte order, with fixed lengths except for the last part. Object names are
// derived here, never taken from the manifest. Legacy objects have no list.
const shardBytes = 1 << 20

func shardHashes(payload []byte) string {
	if len(payload) <= shardBytes {
		return ""
	}
	var hashes []string
	for len(payload) > 0 {
		n := min(shardBytes, len(payload))
		hashes = append(hashes, rawSHA(payload[:n]))
		payload = payload[n:]
	}
	return strings.Join(hashes, ",")
}
func (m BootstrapManifest) validShards() bool {
	if m.ShardHashes == "" {
		return true
	}
	hashes := strings.Split(m.ShardHashes, ",")
	if len(hashes) < 2 || uint64(len(hashes)) != (m.Size+shardBytes-1)/shardBytes {
		return false
	}
	for _, hash := range hashes {
		if !digest(hash) {
			return false
		}
	}
	return true
}

type payloadPart struct {
	url         string
	start, size uint64
	sha         string
}

func (m BootstrapManifest) parts(directory string) []payloadPart {
	if m.ShardHashes == "" {
		return []payloadPart{{directory + m.Payload, 0, m.Size, m.SHA256}}
	}
	var parts []payloadPart
	for i, hash := range strings.Split(m.ShardHashes, ",") {
		start := uint64(i) * shardBytes
		parts = append(parts, payloadPart{fmt.Sprintf("%sbootstrap-%04d.pb", directory, i), start, min(shardBytes, m.Size-start), hash})
	}
	return parts
}

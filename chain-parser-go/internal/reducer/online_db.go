//go:build !xone_compaction_replay

package reducer

import "github.com/cockroachdb/pebble"

type onlineDB = pebble.DB

func openOnlineDB(path string, logger pebble.Logger) (*onlineDB, error) {
	return pebble.Open(path, &pebble.Options{Logger: logger})
}

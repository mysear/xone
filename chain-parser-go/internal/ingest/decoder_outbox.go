package ingest

import (
	"context"
	"encoding/json"
)

// DecoderFailure intentionally excludes the RPC body, provider and error
// message. Both locators are relative to the chain's evidence stores. The
// archive blob key stays deterministic even if offload occurs after delivery.
type DecoderFailure struct {
	Chain         string `json:"chain"`
	EventID       string `json:"event_id"`
	Height        uint64 `json:"height"`
	Stage         string `json:"stage"`
	Code          string `json:"code"`
	Scope         string `json:"scope"`
	RawObject     string `json:"raw_object"`
	ArchiveObject string `json:"archive_object"`
	Digest        string `json:"sha256"`
}

func (a *Archive) decoderBatch() ([]DecoderFailure, error) {
	a.mu.Lock()
	defer a.mu.Unlock()
	if err := a.usable(); err != nil {
		return nil, err
	}
	var batch []DecoderFailure
	for id := range a.pendingDecoderEvents {
		i := a.incidents[id]
		d := a.dlq[i.OpenedBy]
		m := ArchiveManifest{Raw: i.Raw, ContentDigest: i.Raw.Digest}
		batch = append(batch, DecoderFailure{
			Chain: i.Raw.Owner.Chain, EventID: id, Height: i.Raw.Owner.Height,
			Stage: d.Stage, Code: d.Code, Scope: i.Scope, RawObject: i.Raw.ID + ".raw",
			ArchiveObject: m.ObjectKey(), Digest: i.Raw.Digest,
		})
		if len(batch) == 16 {
			break
		}
	}
	return batch, nil
}

func (a *Archive) acknowledgeDecoder(id string) error {
	a.mu.Lock()
	defer a.mu.Unlock()
	if err := a.usable(); err != nil {
		return err
	}
	if _, pending := a.pendingDecoderEvents[id]; !pending {
		return nil
	}
	return a.appendEvent(archiveEvent{Kind: "decoder-ack", DecoderAck: id})
}

// PublishDecoderFailures provides at-least-once delivery. The callback runs
// outside archive locks. An ambiguous send or crash before durable ack repeats
// the same key, never a replay receipt or a canonical state transition.
func (a *Archive) PublishDecoderFailures(ctx context.Context, publish func(context.Context, string, []byte) error) error {
	batch, err := a.decoderBatch()
	if err != nil {
		return err
	}
	for _, event := range batch {
		if err := ctx.Err(); err != nil {
			return err
		}
		body, err := json.Marshal(event)
		if err != nil {
			return err
		}
		if err := publish(ctx, event.Chain+"/"+event.EventID, body); err != nil {
			return err
		}
		if err := a.acknowledgeDecoder(event.EventID); err != nil {
			return err
		}
	}
	return nil
}

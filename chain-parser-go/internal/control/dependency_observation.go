package control

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"strconv"

	"github.com/jackc/pgx/v5"
	"xone/chain-parser-go/internal/domain"
)

// PostgresDependencyObservation contains only nonsecret cluster health and
// chain lease facts. A consumer must match the lease tuple to a live, committed
// journal checkpoint before treating it as published state.
type PostgresDependencyObservation struct {
	ChainKey                string `json:"chain_key"`
	ClusterID               string `json:"cluster_id"`
	HolderSHA256            string `json:"holder_sha256"`
	OwnerService            string `json:"owner_service"`
	OwnerAssignmentVersion  uint64 `json:"owner_assignment_version"`
	WriterEpoch             uint64 `json:"writer_epoch"`
	CanonicalEpoch          uint64 `json:"canonical_epoch"`
	OnlineGeneration        uint64 `json:"online_generation"`
	JournalSeq              uint64 `json:"journal_seq"`
	LeaseRemainingMS        uint64 `json:"lease_remaining_ms"`
	TopicID                 string `json:"topic_id"`
	TopicSHA256             string `json:"topic_sha256"`
	ClientConnections       uint64 `json:"client_connections"`
	UsableClientConnections uint64 `json:"usable_client_connections"`
	SynchronousStandbys     uint64 `json:"synchronous_standbys"`
	MaxFlushLagBytes        uint64 `json:"max_flush_lag_bytes"`
}

const observeDependencySQL = `
	WITH observed_at AS MATERIALIZED (
		SELECT pg_catalog.clock_timestamp() AS stamp
	), primary_status AS MATERIALIZED (
		SELECT NOT pg_catalog.pg_is_in_recovery() AS is_primary,
		       NOT pg_catalog.current_setting('default_transaction_read_only')::boolean AS writable_default,
		       pg_catalog.current_setting('fsync')::boolean AS fsync_enabled,
		       pg_catalog.current_setting('track_activities')::boolean AND
		       pg_catalog.pg_has_role(current_user, 'pg_read_all_stats', 'USAGE') AS readable_stats,
		       pg_catalog.current_setting('max_connections')::bigint AS max_clients,
		       pg_catalog.current_setting('superuser_reserved_connections')::bigint AS superuser_reserved,
		       coalesce(pg_catalog.current_setting('reserved_connections', true), '0')::bigint AS role_reserved
	), primary_wal AS MATERIALIZED (
		SELECT CASE WHEN is_primary THEN pg_catalog.pg_current_wal_flush_lsn() END AS flush_lsn
		FROM primary_status
	), streaming_commands AS MATERIALIZED (
		SELECT pid, pg_catalog.regexp_match(query COLLATE "C",
		  '^START_REPLICATION[[:space:]]+(?:SLOT[[:space:]]+("[0-9a-z_]+"|[0-9a-z_]+)[[:space:]]+)?(?:PHYSICAL[[:space:]]+)?[0-9A-Fa-f]{1,8}/[0-9A-Fa-f]{1,8}(?:[[:space:]]+TIMELINE[[:space:]]+[0-9]{1,10})?[[:space:]]*;?[[:space:]]*$') AS physical
		FROM pg_catalog.pg_stat_activity
		WHERE backend_type='walsender' AND state='active'
	), physical_replicas AS MATERIALIZED (
		SELECT replica.state, replica.sync_state,
		       pg_catalog.pg_wal_lsn_diff(primary_wal.flush_lsn, replica.flush_lsn) AS lag_bytes
		FROM pg_catalog.pg_stat_replication replica
		JOIN streaming_commands command ON command.pid=replica.pid AND command.physical IS NOT NULL
		CROSS JOIN primary_wal
		WHERE command.physical[1] IS NULL OR EXISTS (
			SELECT 1 FROM pg_catalog.pg_replication_slots slot
			WHERE slot.active_pid=replica.pid AND slot.active AND slot.slot_type='physical'
			  AND slot.slot_name::text=pg_catalog.btrim(command.physical[1], '"')
		)
	), synchronous_replicas AS (
		SELECT state, sync_state, lag_bytes, state='streaming' AND sync_state IN ('sync', 'quorum') AS eligible
		FROM physical_replicas
	), metrics AS (
		SELECT count(*) FILTER (WHERE eligible) AS synchronous_standbys,
		       coalesce(max(lag_bytes) FILTER (WHERE eligible), 0)::bigint AS max_flush_lag_bytes,
		       count(*) FILTER (WHERE state IS NULL OR sync_state IS NULL OR
		         (eligible AND (lag_bytes IS NULL OR lag_bytes<0))) AS invalid_lag
		FROM synchronous_replicas
	)
	SELECT r.owner_service, r.assignment_version, l.holder, l.writer_epoch, l.canonical_epoch,
	       l.online_generation, l.journal_seq, floor(extract(epoch FROM (l.expires_at-observed_at.stamp))*1000)::bigint,
	       cluster_identity.system_identifier::text, replace(j.topic_id::text, '-', ''), j.topic_name,
	       p.is_primary, p.writable_default, p.fsync_enabled, p.readable_stats,
	       (SELECT count(*) FROM pg_catalog.pg_stat_activity WHERE backend_type='client backend'),
	       p.max_clients, p.max_clients-p.superuser_reserved-p.role_reserved,
	       metrics.synchronous_standbys, metrics.max_flush_lag_bytes, metrics.invalid_lag
	FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
	JOIN xone.chain_journal_binding j ON j.chain_key=l.chain_key
	CROSS JOIN observed_at CROSS JOIN primary_status p CROSS JOIN metrics
	CROSS JOIN pg_catalog.pg_control_system() cluster_identity
	WHERE l.chain_key=$1 AND l.expires_at>observed_at.stamp
`

// ObserveDependency reads a PostgreSQL primary using only a fixed SELECT
// in a read-only transaction. The observation includes the observer's client
// slot and only counts streaming synchronous replicas with native evidence of
// physical replication. The slotless command is anchored to the physical
// streaming protocol grammar. Raw backend activity is never returned.
func (p *Postgres) ObserveDependency(ctx context.Context, chain string) (PostgresDependencyObservation, error) {
	if domain.ValidateChain(chain) != nil {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_CHAIN")
	}
	tx, err := p.pool.BeginTx(ctx, pgx.TxOptions{IsoLevel: pgx.RepeatableRead, AccessMode: pgx.ReadOnly})
	if err != nil {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_UNAVAILABLE")
	}
	defer func() { _ = tx.Rollback(ctx) }()

	var owner, holder, clusterIdentifier, topicID, topic string
	var assignment, writer, canonical, generation, sequence, remaining int64
	var clients, maxClients, usableClients, standbys, lagBytes, invalidLag int64
	var primary, writableDefault, fsyncEnabled, readableStats bool
	err = tx.QueryRow(ctx, observeDependencySQL, chain).Scan(
		&owner, &assignment, &holder, &writer, &canonical, &generation, &sequence, &remaining,
		&clusterIdentifier, &topicID, &topic, &primary, &writableDefault, &fsyncEnabled, &readableStats,
		&clients, &maxClients, &usableClients, &standbys, &lagBytes, &invalidLag,
	)
	if errors.Is(err, pgx.ErrNoRows) {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_LEASE_NOT_CURRENT")
	}
	if err != nil {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_UNAVAILABLE")
	}
	if !primary || !writableDefault {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_PRIMARY_NOT_WRITABLE")
	}
	if !fsyncEnabled {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_DURABILITY_DISABLED")
	}
	if !readableStats || clients < 1 || maxClients < clients || usableClients < 1 || usableClients > maxClients ||
		standbys < 0 || lagBytes < 0 || invalidLag != 0 {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_STATISTICS_UNAVAILABLE")
	}
	if (owner != "chain-parser-go" && owner != "chain-parser-rust") || holder == "" || assignment <= 0 || writer <= 0 ||
		canonical <= 0 || generation <= 0 || sequence <= 0 || remaining <= 0 || remaining > 3_600_000 {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_LEASE_NOT_CURRENT")
	}
	id, err := strconv.ParseInt(clusterIdentifier, 10, 64)
	if err != nil || id == 0 {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_CLUSTER_ID")
	}
	if topic == "" || len(topicID) != 32 || topicID == "00000000000000000000000000000000" {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_JOURNAL_BINDING")
	}
	if err = tx.Commit(ctx); err != nil {
		return PostgresDependencyObservation{}, errors.New("CONTROL_DEPENDENCY_UNAVAILABLE")
	}
	clusterHash := sha256.Sum256([]byte(strconv.FormatInt(id, 10)))
	holderHash := sha256.Sum256([]byte(holder))
	topicHash := sha256.Sum256([]byte(topic))
	return PostgresDependencyObservation{
		ChainKey: chain, ClusterID: hex.EncodeToString(clusterHash[:]), HolderSHA256: hex.EncodeToString(holderHash[:]),
		OwnerService: owner, OwnerAssignmentVersion: uint64(assignment), WriterEpoch: uint64(writer), CanonicalEpoch: uint64(canonical),
		OnlineGeneration: uint64(generation), JournalSeq: uint64(sequence), LeaseRemainingMS: uint64(remaining),
		TopicID: topicID, TopicSHA256: hex.EncodeToString(topicHash[:]),
		ClientConnections: uint64(clients), UsableClientConnections: uint64(usableClients), SynchronousStandbys: uint64(standbys),
		MaxFlushLagBytes: uint64(lagBytes),
	}, nil
}

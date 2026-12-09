package control

import (
	"context"
	"errors"
	"math"
	"strings"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/pgxpool"
	"xone/chain-parser-go/internal/domain"
)

type Lease struct {
	Chain          string
	Holder         string
	Owner          string
	Assignment     uint64
	WriterEpoch    uint64
	ExpiresMS      uint64
	Generation     uint64
	CanonicalEpoch uint64
	JournalSeq     uint64
}
type Postgres struct{ pool *pgxpool.Pool }

var ErrLeaseNotOwned = errors.New("LEASE_NOT_OWNED")

const writableSession = `NOT pg_catalog.pg_is_in_recovery() AND NOT pg_catalog.current_setting('transaction_read_only')::boolean`

// Observer exposes only the existing read-only evidence queries. Opening an
// observer does not assert that the endpoint can serve write authority.
type Observer interface {
	Close()
	ObserveCommittedProjection(context.Context, string) (CommittedProjection, error)
	ObserveCommittedHolder(context.Context, domain.SnapshotRef) (string, error)
	ObserveCommittedJournal(context.Context, domain.SnapshotRef) (CommittedProjection, error)
	ObserveDependency(context.Context, string) (PostgresDependencyObservation, error)
}

func Open(ctx context.Context, dsn string) (*Postgres, error) {
	return OpenConfigured(ctx, dsn, "", true)
}

func OpenConfigured(ctx context.Context, dsn, secretDirectory string, allowPlaintext bool) (*Postgres, error) {
	return openConfigured(ctx, dsn, secretDirectory, allowPlaintext, true)
}

func OpenObserverConfigured(ctx context.Context, dsn, secretDirectory string, allowPlaintext bool) (Observer, error) {
	p, err := openConfigured(ctx, dsn, secretDirectory, allowPlaintext, false)
	if err != nil {
		return nil, err
	}
	return p, nil
}

func openConfigured(ctx context.Context, dsn, secretDirectory string, allowPlaintext, requireWritable bool) (*Postgres, error) {
	cfg, e := explicitConfig(dsn, secretDirectory, allowPlaintext)
	if e != nil {
		return nil, errors.New("CONTROL_DSN_INVALID")
	}
	if cfg.ConnConfig.Host == "" || cfg.ConnConfig.Database == "" || cfg.ConnConfig.User == "" {
		return nil, errors.New("CONTROL_DSN_INCOMPLETE")
	}
	return openControlPool(ctx, cfg, requireWritable)
}

func openControlPool(ctx context.Context, cfg *pgxpool.Config, requireWritable bool) (*Postgres, error) {
	cfg.MaxConns = 4
	cfg.ConnConfig.ConnectTimeout = 3 * time.Second
	if requireWritable {
		cfg.ConnConfig.ValidateConnect = validateWritableConnection
	}
	p, e := pgxpool.NewWithConfig(ctx, cfg)
	if e != nil {
		return nil, errors.New("CONTROL_CONNECT")
	}
	if e = p.Ping(ctx); e != nil {
		p.Close()
		return nil, errors.New("CONTROL_CONNECT")
	}
	return &Postgres{p}, nil
}
func (p *Postgres) Close() { p.pool.Close() }

func validateWritableConnection(ctx context.Context, connection *pgconn.PgConn) error {
	result, err := connection.Exec(ctx, `SELECT `+writableSession).ReadAll()
	if err != nil {
		return err
	}
	if len(result) != 1 || len(result[0].Rows) != 1 || len(result[0].Rows[0]) != 1 || string(result[0].Rows[0][0]) != "t" {
		return errors.New("CONTROL_POSTGRES_NOT_WRITABLE")
	}
	return nil
}

func retireConnection(ctx context.Context, acquired *pgxpool.Conn) {
	// Remove only the observed read-only connection. Its close is bounded by
	// this operation and does not reuse or retry the rejected statement.
	closeCtx, cancel := context.WithTimeout(ctx, 200*time.Millisecond)
	defer cancel()
	_ = acquired.Hijack().Close(closeCtx)
}

func retireReadOnlyWrite(ctx context.Context, acquired *pgxpool.Conn, err error) {
	var pgError *pgconn.PgError
	if errors.As(err, &pgError) && pgError.Code == "25006" {
		retireConnection(ctx, acquired)
	}
}

func (p *Postgres) execWrite(ctx context.Context, sql string, args ...any) (pgconn.CommandTag, error) {
	acquired, err := p.pool.Acquire(ctx)
	if err != nil {
		return pgconn.CommandTag{}, err
	}
	defer acquired.Release()
	tag, err := acquired.Exec(ctx, sql, args...)
	retireReadOnlyWrite(ctx, acquired, err)
	return tag, err
}

func (p *Postgres) scanWrite(ctx context.Context, sql string, args []any, destinations ...any) error {
	acquired, err := p.pool.Acquire(ctx)
	if err != nil {
		return err
	}
	defer acquired.Release()
	err = acquired.QueryRow(ctx, sql, args...).Scan(destinations...)
	retireReadOnlyWrite(ctx, acquired, err)
	return err
}

func (p *Postgres) checkAuthority(ctx context.Context, exists string, args ...any) (bool, error) {
	acquired, err := p.pool.Acquire(ctx)
	if err != nil {
		return false, err
	}
	defer acquired.Release()
	var writable, allowed bool
	if err = acquired.QueryRow(ctx, `SELECT (`+writableSession+`), EXISTS (`+exists+`)`, args...).Scan(&writable, &allowed); err != nil {
		return false, err
	}
	if !writable {
		retireConnection(ctx, acquired)
		return false, errors.New("CONTROL_POSTGRES_NOT_WRITABLE")
	}
	return allowed, nil
}

func (p *Postgres) Project(ctx context.Context, chain, owner string, assignment uint64, hash, release string) error {
	if assignment == 0 || assignment > math.MaxInt64 {
		return errors.New("CONTROL_ASSIGNMENT_RANGE")
	}
	tag, e := p.execWrite(ctx, `INSERT INTO xone.chain_registry(chain_key,owner_service,assignment_version,config_public_hash,config_release) VALUES($1,$2,$3,$4,$5) ON CONFLICT(chain_key) DO UPDATE SET config_public_hash=EXCLUDED.config_public_hash,config_release=EXCLUDED.config_release WHERE chain_registry.owner_service=EXCLUDED.owner_service AND chain_registry.assignment_version=EXCLUDED.assignment_version`, chain, owner, int64(assignment), hash, release)
	if e != nil {
		return errors.New("CONTROL_PROJECTION_FAILED")
	}
	if tag.RowsAffected() != 1 {
		return errors.New("CONTROL_OWNER_ASSIGNMENT_MISMATCH")
	}
	return nil
}
func (p *Postgres) scanLease(ctx context.Context, lease Lease, sql string, args ...any) (Lease, error) {
	var epoch, expires, gen, canonical, seq int64
	if e := p.scanWrite(ctx, sql, args, &epoch, &expires, &gen, &canonical, &seq); e != nil {
		if errors.Is(e, pgx.ErrNoRows) {
			return Lease{}, ErrLeaseNotOwned
		}
		return Lease{}, errors.New("CONTROL_LEASE_QUERY")
	}
	if epoch <= 0 || expires <= 0 || gen < 0 || canonical <= 0 || seq < 0 {
		return Lease{}, errors.New("CONTROL_LEASE_CORRUPT")
	}
	lease.WriterEpoch = uint64(epoch)
	lease.ExpiresMS = uint64(expires)
	lease.Generation = uint64(gen)
	lease.CanonicalEpoch = uint64(canonical)
	lease.JournalSeq = uint64(seq)
	return lease, nil
}
func (p *Postgres) Acquire(ctx context.Context, chain, owner string, assignment uint64, holder string, ttlMS uint64) (Lease, error) {
	if holder == "" || owner == "" || ttlMS < 1000 || ttlMS > 3600000 || assignment == 0 || assignment > math.MaxInt64 {
		return Lease{}, errors.New("LEASE_ARGUMENT")
	}
	return p.scanLease(ctx, Lease{Chain: chain, Holder: holder, Owner: owner, Assignment: assignment}, `WITH owned AS (SELECT chain_key FROM xone.chain_registry WHERE chain_key=$1 AND owner_service=$2 AND assignment_version=$3 FOR SHARE), acquired AS (INSERT INTO xone.chain_lease(chain_key,holder,writer_epoch,expires_at) SELECT chain_key,$4,nextval('xone.writer_epoch_sequence'),clock_timestamp()+$5::bigint*interval '1 millisecond' FROM owned ON CONFLICT(chain_key) DO UPDATE SET holder=EXCLUDED.holder,writer_epoch=GREATEST(chain_lease.writer_epoch+1,EXCLUDED.writer_epoch),expires_at=EXCLUDED.expires_at WHERE chain_lease.expires_at<=clock_timestamp() RETURNING *), audit AS (INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch) SELECT chain_key,'LEASE_ACQUIRED',holder,writer_epoch FROM acquired) SELECT writer_epoch,(extract(epoch FROM expires_at)*1000)::bigint,online_generation,canonical_epoch,journal_seq FROM acquired`, chain, owner, int64(assignment), holder, int64(ttlMS))
}

// BindJournalTopic compares an active lease's broker topic identity with the
// durable binding. Initialization requires proof from the journal read.
func (p *Postgres) BindJournalTopic(ctx context.Context, l Lease, name, topicID string, allowInitialize bool) error {
	if l.Assignment == 0 || l.Assignment > math.MaxInt64 || l.WriterEpoch == 0 || l.WriterEpoch > math.MaxInt64 || l.Holder == "" {
		return errors.New("LEASE_ARGUMENT")
	}
	invalidName := len(name) == 0 || len(name) > 249 || name == "." || name == ".." || strings.IndexFunc(name, func(r rune) bool {
		return !(r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || r == '.' || r == '_' || r == '-')
	}) >= 0
	invalidID := len(topicID) != 32 || topicID == "00000000000000000000000000000000" || strings.IndexFunc(topicID, func(r rune) bool {
		return !(r >= '0' && r <= '9' || r >= 'a' && r <= 'f')
	}) >= 0
	if invalidName || invalidID {
		return errors.New("JOURNAL_TOPIC_BINDING_INVALID")
	}
	var result string
	err := p.scanWrite(ctx, `SELECT xone.bind_journal_topic($1,$2,$3,$4,$5,$6,$7::text::uuid,$8)`,
		[]any{l.Chain, l.Owner, int64(l.Assignment), l.Holder, int64(l.WriterEpoch), name, topicID, allowInitialize}, &result)
	if err != nil {
		return errors.New("CONTROL_JOURNAL_TOPIC_BINDING")
	}
	switch result {
	case "OK":
		return nil
	case "LEASE_EXPIRED_OR_FENCED", "JOURNAL_TOPIC_ID_CHANGED", "JOURNAL_TOPIC_BINDING_UNPROVEN", "JOURNAL_TOPIC_BINDING_INVALID":
		return errors.New(result)
	default:
		return errors.New("CONTROL_JOURNAL_TOPIC_BINDING")
	}
}

// CheckStandbyAuthority distinguishes a live peer with this same assignment
// from an acquisition rejected because the registry changed or the lease ended.
func (p *Postgres) CheckStandbyAuthority(ctx context.Context, chain, owner string, assignment uint64, holder string) error {
	if assignment == 0 || assignment > math.MaxInt64 || holder == "" {
		return errors.New("CONTROL_STANDBY_ARGUMENT")
	}
	allowed, err := p.checkAuthority(ctx, `
		SELECT 1 FROM xone.chain_registry r JOIN xone.chain_lease l ON l.chain_key=r.chain_key
		WHERE r.chain_key=$1 AND r.owner_service=$2 AND r.assignment_version=$3
		  AND l.holder<>$4 AND l.expires_at>clock_timestamp()
	`, chain, owner, int64(assignment), holder)
	if err != nil {
		return errors.New("CONTROL_STANDBY_UNAVAILABLE")
	}
	if !allowed {
		return errors.New("CONTROL_STANDBY_NOT_OWNED_BY_PEER")
	}
	return nil
}
func (p *Postgres) Renew(ctx context.Context, l Lease, ttlMS uint64) (Lease, error) {
	if ttlMS > 3600000 {
		return Lease{}, errors.New("LEASE_ARGUMENT")
	}
	return p.scanLease(ctx, l, `
		UPDATE xone.chain_lease l
		SET expires_at=clock_timestamp()+$4::bigint*interval '1 millisecond'
		FROM xone.chain_registry r
		WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
		  AND r.chain_key=l.chain_key AND r.owner_service=$5 AND r.assignment_version=$6
		RETURNING l.writer_epoch,(extract(epoch FROM l.expires_at)*1000)::bigint,l.online_generation,l.canonical_epoch,l.journal_seq
	`, l.Chain, l.Holder, int64(l.WriterEpoch), int64(ttlMS), l.Owner, int64(l.Assignment))
}
func (p *Postgres) Check(ctx context.Context, l Lease, minRemainingMS uint64) error {
	ok, e := p.checkAuthority(ctx, `
		SELECT 1 FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3
		  AND l.expires_at>clock_timestamp()+$4::bigint*interval '1 millisecond'
		  AND r.owner_service=$5 AND r.assignment_version=$6
	`, l.Chain, l.Holder, int64(l.WriterEpoch), int64(minRemainingMS), l.Owner, int64(l.Assignment))
	if e != nil {
		return errors.New("CONTROL_UNAVAILABLE")
	}
	if !ok {
		return errors.New("LEASE_EXPIRED_OR_FENCED")
	}
	return nil
}

// CheckCommittedReference checks the current registry, lease, and committed
// projection together before exposing a locally held snapshot.
func (p *Postgres) CheckCommittedReference(ctx context.Context, l Lease, r domain.SnapshotRef) error {
	if err := l.ValidateCommit(r); err != nil {
		return err
	}
	if l.Assignment == 0 || l.Assignment > math.MaxInt64 || l.WriterEpoch == 0 || l.WriterEpoch > math.MaxInt64 ||
		r.OnlineGeneration == 0 || r.CanonicalEpoch == 0 || r.JournalSeq == 0 {
		return errors.New("CONTROL_READ_REFERENCE_RANGE")
	}
	ok, err := p.checkAuthority(ctx, `
		SELECT 1 FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
		WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
		  AND r.owner_service=$4 AND r.assignment_version=$5
		  AND l.online_generation=$6 AND l.canonical_epoch=$7 AND l.journal_seq=$8
	`, l.Chain, l.Holder, int64(l.WriterEpoch), l.Owner, int64(l.Assignment),
		int64(r.OnlineGeneration), int64(r.CanonicalEpoch), int64(r.JournalSeq))
	if err != nil {
		return errors.New("CONTROL_UNAVAILABLE")
	}
	if !ok {
		return errors.New("LEASE_EXPIRED_OR_FENCED")
	}
	return nil
}

// CheckJournalAssignment admits a current assignment or an audited predecessor.
// A predecessor contributes recovery watermarks and has no publication rights.
func (p *Postgres) CheckJournalAssignment(ctx context.Context, l Lease, r domain.SnapshotRef) (current bool, err error) {
	if r.Block.ChainKey != l.Chain || r.OwnerAssignmentVersion == 0 || r.OwnerAssignmentVersion > l.Assignment {
		return false, errors.New("JOURNAL_OWNER_MISMATCH")
	}
	if r.OwnerAssignmentVersion == l.Assignment {
		if r.OwnerService != l.Owner {
			return false, errors.New("JOURNAL_OWNER_MISMATCH")
		}
		return true, nil
	}
	var predecessor bool
	e := p.pool.QueryRow(ctx, "SELECT xone.owner_assignment_precedes($1,$2,$3,$4,$5)",
		l.Chain, r.OwnerService, int64(r.OwnerAssignmentVersion), l.Owner, int64(l.Assignment)).Scan(&predecessor)
	if e != nil {
		return false, errors.New("CONTROL_OWNER_MIGRATION_QUERY")
	}
	if !predecessor {
		return false, errors.New("JOURNAL_OWNER_MISMATCH")
	}
	return false, nil
}

func (p *Postgres) AllocateBaseline(ctx context.Context, l Lease, floor domain.SnapshotRef) (Lease, error) {
	if floor.WriterEpoch >= math.MaxInt64 || floor.OnlineGeneration >= math.MaxInt64 || floor.JournalSeq >= math.MaxInt64 || floor.CanonicalEpoch > math.MaxInt64 {
		return Lease{}, errors.New("CONTROL_VERSION_RANGE")
	}
	return p.scanLease(ctx, l, `
		WITH changed AS (
		  UPDATE xone.chain_lease l
		  SET writer_epoch=GREATEST(l.writer_epoch,$4::bigint+1),online_generation=GREATEST(l.online_generation,$5::bigint)+1,
		      canonical_epoch=GREATEST(l.canonical_epoch,$6::bigint),journal_seq=GREATEST(l.journal_seq,$7::bigint)
		  FROM xone.chain_registry r
		  WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
		    AND r.chain_key=l.chain_key AND r.owner_service=$8 AND r.assignment_version=$9
		  RETURNING l.*
		), audit AS (
		  INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch)
		  SELECT chain_key,'BASELINE_ALLOCATED',holder,writer_epoch FROM changed
		)
		SELECT writer_epoch,(extract(epoch FROM expires_at)*1000)::bigint,online_generation,canonical_epoch,journal_seq FROM changed
	`, l.Chain, l.Holder, int64(l.WriterEpoch), int64(floor.WriterEpoch), int64(floor.OnlineGeneration), int64(floor.CanonicalEpoch), int64(floor.JournalSeq), l.Owner, int64(l.Assignment))
}
func (l Lease) ValidateCommit(r domain.SnapshotRef) error {
	if r.Block.ChainKey != l.Chain || r.OwnerService != l.Owner || r.OwnerAssignmentVersion != l.Assignment || r.WriterEpoch != l.WriterEpoch {
		return errors.New("CONTROL_COMMIT_FENCE_MISMATCH")
	}
	if r.OnlineGeneration > math.MaxInt64 || r.CanonicalEpoch > math.MaxInt64 || r.JournalSeq > math.MaxInt64 {
		return errors.New("CONTROL_VERSION_RANGE")
	}
	return nil
}
func (p *Postgres) Committed(ctx context.Context, l Lease, r domain.SnapshotRef) error {
	return p.commitProjection(ctx, l, r, nil, "", "")
}

func (p *Postgres) commitProjection(ctx context.Context, l Lease, r domain.SnapshotRef, floor []byte, topic, topicID string) error {
	if err := l.ValidateCommit(r); err != nil {
		return err
	}
	tag, e := p.execWrite(ctx, `
		UPDATE xone.chain_lease l
		SET online_generation=GREATEST(l.online_generation,$4),canonical_epoch=GREATEST(l.canonical_epoch,$5),
		    journal_seq=GREATEST(l.journal_seq,$6),
		    journal_recovery_floor=CASE WHEN $6>l.journal_seq THEN $9::jsonb
		         WHEN $6=l.journal_seq THEN COALESCE(l.journal_recovery_floor,$9::jsonb)
		         ELSE l.journal_recovery_floor END
		FROM xone.chain_registry r
		WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
		  AND r.chain_key=l.chain_key AND r.owner_service=$7 AND r.assignment_version=$8
		  AND ($9::jsonb IS NULL OR (
		    ($6>l.journal_seq OR ($6=l.journal_seq AND (l.journal_recovery_floor IS NULL OR l.journal_recovery_floor=$9::jsonb)))
		    AND EXISTS (SELECT 1 FROM xone.chain_journal_binding b WHERE b.chain_key=l.chain_key
		                AND b.topic_name=$10 AND replace(b.topic_id::text,'-','')=$11)
		  ))
	`, l.Chain, l.Holder, int64(l.WriterEpoch), int64(r.OnlineGeneration), int64(r.CanonicalEpoch), int64(r.JournalSeq), l.Owner, int64(l.Assignment), floor, topic, topicID)
	if e != nil {
		return errors.New("CONTROL_COMMIT_PROJECTION")
	}
	if tag.RowsAffected() != 1 {
		return errors.New("LEASE_EXPIRED_OR_FENCED")
	}
	return nil
}
func (p *Postgres) Release(ctx context.Context, l Lease) error {
	_, e := p.execWrite(ctx, `UPDATE xone.chain_lease SET expires_at=clock_timestamp() WHERE chain_key=$1 AND holder=$2 AND writer_epoch=$3`, l.Chain, l.Holder, int64(l.WriterEpoch))
	if e != nil {
		return errors.New("CONTROL_RELEASE")
	}
	return nil
}

mod postgres_tls;
mod recovery_floor;

pub use recovery_floor::JournalRecoveryFloor;

use std::{future::Future, path::Path, sync::Arc, time::Duration};

use postgres_tls::ConnectionConfig;
use tokio::{sync::Mutex, task::JoinHandle};
use tokio_postgres::{error::SqlState, types::ToSql, Client, NoTls, Row};
use xone_domain::{err, Result, SnapshotRef};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug)]
pub struct Lease {
    pub chain: String,
    pub owner_service: String,
    pub assignment: u64,
    pub holder: String,
    pub writer_epoch: u64,
    pub expires_ms: u64,
    pub generation: u64,
    pub canonical_epoch: u64,
    pub journal_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BaselineStamp {
    pub writer_epoch: u64,
    pub generation: u64,
    pub canonical_epoch: u64,
    /// The projected predecessor. The baseline itself is the next sequence.
    pub journal_seq: u64,
}

impl BaselineStamp {
    pub fn preview(lease: &Lease, floor: &SnapshotRef) -> Result<Self> {
        let advance = |value: u64, steps: u64| {
            let value = value
                .checked_add(steps)
                .ok_or_else(|| err("CONTROL_VERSION_RANGE"))?;
            i(value)?;
            Ok::<_, xone_domain::Error>(value)
        };
        let stamp = Self {
            writer_epoch: lease.writer_epoch.max(advance(floor.writer_epoch, 1)?),
            generation: advance(lease.generation.max(floor.online_generation), 1)?,
            canonical_epoch: lease.canonical_epoch.max(floor.canonical_epoch),
            journal_seq: lease.journal_seq.max(floor.journal_seq),
        };
        i(stamp.writer_epoch)?;
        i(stamp.canonical_epoch)?;
        // Both the baseline and its possible revocation must be projectable.
        advance(stamp.journal_seq, 2)?;
        Ok(stamp)
    }
}

#[derive(Clone)]
pub struct Postgres {
    connection: Arc<PostgresConnection>,
}
struct PostgresConnection {
    config: ConnectionConfig,
    client: Mutex<ConnectionClient>,
}

struct ConnectionClient {
    active: Option<Arc<Client>>,
    reconnect: Option<JoinHandle<Result<Arc<Client>>>>,
}

fn i(v: u64) -> Result<i64> {
    i64::try_from(v).map_err(|_| err("CONTROL_VERSION_RANGE"))
}
fn lease(row: Option<Row>, chain: &str, owner: &str, assignment: u64, holder: &str) -> Result<Lease> {
    let r = row.ok_or_else(|| err("LEASE_NOT_OWNED"))?;
    let values = (0..5)
        .map(|n| u64::try_from(r.get::<_, i64>(n)).map_err(|_| err("CONTROL_LEASE_CORRUPT")))
        .collect::<Result<Vec<_>>>()?;
    Ok(Lease {
        chain: chain.into(),
        owner_service: owner.into(),
        assignment,
        holder: holder.into(),
        writer_epoch: values[0],
        expires_ms: values[1],
        generation: values[2],
        canonical_epoch: values[3],
        journal_seq: values[4],
    })
}

pub fn validate_dsn(dsn: &str, allow_plaintext: bool, secret_dir: &Path) -> Result<()> {
    ConnectionConfig::parse(dsn, allow_plaintext, secret_dir).map(|_| ())
}

impl Postgres {
    pub async fn open(dsn: &str, allow_plaintext: bool, secret_dir: &Path) -> Result<Self> {
        let config = ConnectionConfig::parse(dsn, allow_plaintext, secret_dir)?;
        let client = tokio::time::timeout(CONNECT_TIMEOUT, Self::connect(&config))
            .await
            .map_err(|_| err("CONTROL_CONNECT"))??;
        Ok(Self {
            connection: Arc::new(PostgresConnection {
                config,
                client: Mutex::new(ConnectionClient {
                    active: Some(client),
                    reconnect: None,
                }),
            }),
        })
    }

    async fn connect(config: &ConnectionConfig) -> Result<Arc<Client>> {
        let client = if let Some(tls) = &config.tls {
            let (client, connection) = config
                .postgres
                .connect(tls.clone())
                .await
                .map_err(|_| err("CONTROL_CONNECT"))?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
        } else {
            let (client, connection) = config
                .postgres
                .connect(NoTls)
                .await
                .map_err(|_| err("CONTROL_CONNECT"))?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            client
        };
        Ok(Arc::new(client))
    }

    // Each SQL operation selects one client before sending its request. A
    // closed or retired client is replaced only for the next operation.
    async fn client(&self) -> Result<Arc<Client>> {
        self.client_with(|config| async move { Self::connect(&config).await })
            .await
    }

    async fn client_with<F>(
        &self,
        connect: impl FnOnce(ConnectionConfig) -> F + Send,
    ) -> Result<Arc<Client>>
    where
        F: Future<Output = Result<Arc<Client>>> + Send + 'static,
    {
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            let mut client = self.connection.client.lock().await;
            if client.active.as_ref().is_none_or(|active| active.is_closed()) {
                let reconnect = client.reconnect.get_or_insert_with(|| {
                    let handshake = connect(self.connection.config.clone());
                    tokio::spawn(async move {
                        tokio::time::timeout(CONNECT_TIMEOUT, handshake)
                            .await
                            .map_err(|_| err("CONTROL_CONNECT"))?
                    })
                });
                // Await by reference: a shorter caller deadline can abandon
                // its wait without resetting the shared handshake.
                let connected = reconnect.await;
                client.reconnect = None;
                client.active = Some(connected.map_err(|_| err("CONTROL_CONNECT"))??);
            }
            client.active.clone().ok_or_else(|| err("CONTROL_CONNECT"))
        })
        .await
        .map_err(|_| err("CONTROL_CONNECT"))?
    }

    async fn retire_if_current(&self, observed: &Arc<Client>) {
        let mut client = self.connection.client.lock().await;
        if client.active.as_ref().is_some_and(|active| Arc::ptr_eq(active, observed)) {
            client.active = None;
        }
    }

    async fn write_result<T>(
        &self,
        client: &Arc<Client>,
        result: std::result::Result<T, tokio_postgres::Error>,
        code: &'static str,
    ) -> Result<T> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => {
                if error.code() == Some(&SqlState::READ_ONLY_SQL_TRANSACTION) {
                    self.retire_if_current(client).await;
                }
                Err(err(code))
            }
        }
    }

    async fn query_authority(
        &self,
        lease_query: &str,
        parameters: &[&(dyn ToSql + Sync)],
        unavailable: &'static str,
    ) -> Result<bool> {
        // An intact lease row on a replica cannot authorize serving or
        // publication. Observe the database role and the lease together.
        let sql = format!(
            "SELECT writable, CASE WHEN writable THEN EXISTS ({lease_query}) ELSE false END
             FROM (SELECT NOT pg_catalog.pg_is_in_recovery()
                          AND NOT pg_catalog.current_setting('transaction_read_only')::boolean AS writable
                   OFFSET 0) role_proof"
        );
        let client = self.client().await?;
        let row = client
            .query_one(&sql, parameters)
            .await
            .map_err(|_| err(unavailable))?;
        if !row.get::<_, bool>(0) {
            self.retire_if_current(&client).await;
            return Ok(false);
        }
        Ok(row.get(1))
    }
    pub async fn project(
        &self,
        chain: &str,
        owner: &str,
        assignment: u64,
        hash: &str,
        release: &str,
    ) -> Result<()> {
        let client = self.client().await?;
        let result = client.execute(
            "INSERT INTO xone.chain_registry(chain_key,owner_service,assignment_version,config_public_hash,config_release)
             VALUES($1,$2,$3,$4,$5) ON CONFLICT(chain_key) DO UPDATE
             SET config_public_hash=EXCLUDED.config_public_hash,config_release=EXCLUDED.config_release
             WHERE chain_registry.owner_service=EXCLUDED.owner_service
               AND chain_registry.assignment_version=EXCLUDED.assignment_version",
            &[&chain, &owner, &i(assignment)?, &hash, &release],
        ).await;
        let changed = self.write_result(&client, result, "CONTROL_PROJECTION_FAILED").await?;
        if changed != 1 {
            return Err(err("CONTROL_OWNER_ASSIGNMENT_MISMATCH"));
        }
        Ok(())
    }
    pub async fn acquire(
        &self,
        chain: &str,
        owner: &str,
        assignment: u64,
        holder: &str,
        ttl: u64,
    ) -> Result<Lease> {
        let client = self.client().await?;
        let result = client.query_opt(
            "WITH owned AS (
                SELECT chain_key FROM xone.chain_registry
                WHERE chain_key=$1 AND owner_service=$2 AND assignment_version=$3 FOR SHARE
             ), acquired AS (
                INSERT INTO xone.chain_lease(chain_key,holder,writer_epoch,expires_at)
                SELECT chain_key,$4,nextval('xone.writer_epoch_sequence'),
                       clock_timestamp()+$5::bigint*interval '1 millisecond'
                FROM owned ON CONFLICT(chain_key) DO UPDATE
                SET holder=EXCLUDED.holder,writer_epoch=GREATEST(chain_lease.writer_epoch+1,EXCLUDED.writer_epoch),
                    expires_at=EXCLUDED.expires_at
                WHERE chain_lease.expires_at<=clock_timestamp() RETURNING *
             ), audit AS (
                INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch)
                SELECT chain_key,'LEASE_ACQUIRED',holder,writer_epoch FROM acquired
             )
             SELECT writer_epoch,(extract(epoch FROM expires_at)*1000)::bigint,
                    online_generation,canonical_epoch,journal_seq FROM acquired",
            &[&chain, &owner, &i(assignment)?, &holder, &i(ttl)?],
        ).await;
        let row = self.write_result(&client, result, "CONTROL_LEASE_QUERY").await?;
        lease(row, chain, owner, assignment, holder)
    }

    /// Compare the broker's topic identity under the active PG lease.
    /// Initialization requires proof from the journal read.
    pub async fn bind_journal_topic(
        &self,
        lease: &Lease,
        name: &str,
        topic_id: &str,
        allow_initialize: bool,
    ) -> Result<()> {
        if lease.assignment == 0 || lease.writer_epoch == 0 || lease.holder.is_empty() {
            return Err(err("LEASE_ARGUMENT"));
        }
        let assignment = i(lease.assignment).map_err(|_| err("LEASE_ARGUMENT"))?;
        let writer_epoch = i(lease.writer_epoch).map_err(|_| err("LEASE_ARGUMENT"))?;
        let valid_name = !name.is_empty()
            && name.len() <= 249
            && name != "."
            && name != ".."
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        let valid_id = topic_id.len() == 32
            && topic_id != "00000000000000000000000000000000"
            && topic_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid_name || !valid_id {
            return Err(err("JOURNAL_TOPIC_BINDING_INVALID"));
        }
        let client = self.client().await?;
        let result = client
            .query_one(
                "SELECT xone.bind_journal_topic($1,$2,$3,$4,$5,$6,$7::text::uuid,$8)",
                &[
                    &lease.chain,
                    &lease.owner_service,
                    &assignment,
                    &lease.holder,
                    &writer_epoch,
                    &name,
                    &topic_id,
                    &allow_initialize,
                ],
            )
            .await;
        let row = self.write_result(&client, result, "CONTROL_JOURNAL_TOPIC_BINDING").await?;
        let status: &str = row
            .try_get(0)
            .map_err(|_| err("CONTROL_JOURNAL_TOPIC_BINDING"))?;
        match status {
            "OK" => Ok(()),
            "LEASE_EXPIRED_OR_FENCED" => Err(err("LEASE_EXPIRED_OR_FENCED")),
            "JOURNAL_TOPIC_ID_CHANGED" => Err(err("JOURNAL_TOPIC_ID_CHANGED")),
            "JOURNAL_TOPIC_BINDING_UNPROVEN" => Err(err("JOURNAL_TOPIC_BINDING_UNPROVEN")),
            "JOURNAL_TOPIC_BINDING_INVALID" => Err(err("JOURNAL_TOPIC_BINDING_INVALID")),
            _ => Err(err("CONTROL_JOURNAL_TOPIC_BINDING")),
        }
    }

    pub async fn standby_permitted(
        &self,
        chain: &str,
        owner: &str,
        assignment: u64,
        holder: &str,
    ) -> Result<bool> {
        if assignment == 0 || holder.is_empty() {
            return Err(err("CONTROL_STANDBY_ARGUMENT"));
        }
        self.query_authority(
            "SELECT 1 FROM xone.chain_registry r JOIN xone.chain_lease l USING (chain_key)
             WHERE r.chain_key=$1 AND r.owner_service=$2 AND r.assignment_version=$3
               AND l.holder<>$4 AND l.expires_at>clock_timestamp()",
            &[&chain, &owner, &i(assignment)?, &holder],
            "CONTROL_STANDBY_UNAVAILABLE",
        ).await
    }

    pub async fn renew(&self, l: &Lease, ttl: u64) -> Result<Lease> {
        let client = self.client().await?;
        let result = client.query_opt(
            "WITH owned AS (
                SELECT chain_key FROM xone.chain_registry
                WHERE chain_key=$1 AND owner_service=$5 AND assignment_version=$6 FOR SHARE
             )
             UPDATE xone.chain_lease l
             SET expires_at=clock_timestamp()+$4::bigint*interval '1 millisecond'
             FROM owned
             WHERE l.chain_key=owned.chain_key AND l.holder=$2
               AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
             RETURNING l.writer_epoch,(extract(epoch FROM l.expires_at)*1000)::bigint,
                       l.online_generation,l.canonical_epoch,l.journal_seq",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?, &i(ttl)?, &l.owner_service, &i(l.assignment)?],
        ).await;
        let row = self.write_result(&client, result, "CONTROL_LEASE_QUERY").await?;
        lease(row, &l.chain, &l.owner_service, l.assignment, &l.holder)
    }
    pub async fn check(&self, l: &Lease, remaining: u64) -> Result<()> {
        let authorized = self.query_authority(
            "SELECT 1 FROM xone.chain_lease l JOIN xone.chain_registry r USING (chain_key)
             WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3
               AND l.expires_at>clock_timestamp()+$4::bigint*interval '1 millisecond'
               AND r.owner_service=$5 AND r.assignment_version=$6",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?, &i(remaining)?, &l.owner_service, &i(l.assignment)?],
            "CONTROL_UNAVAILABLE",
        ).await?;
        if !authorized {
            return Err(err("LEASE_EXPIRED_OR_FENCED"));
        }
        Ok(())
    }

    /// An audited predecessor supplies recovery watermarks only.
    pub async fn check_journal_assignment(&self, l: &Lease, r: &SnapshotRef) -> Result<bool> {
        if r.block.chain_key != l.chain || r.owner_assignment_version == 0
            || r.owner_assignment_version > l.assignment
        {
            return Err(err("JOURNAL_OWNER_MISMATCH"));
        }
        if r.owner_assignment_version == l.assignment {
            if r.owner_service != l.owner_service {
                return Err(err("JOURNAL_OWNER_MISMATCH"));
            }
            return Ok(true);
        }
        let row = self.client().await?.query_one(
            "SELECT xone.owner_assignment_precedes($1,$2,$3,$4,$5)",
            &[&l.chain, &r.owner_service, &i(r.owner_assignment_version)?, &l.owner_service, &i(l.assignment)?],
        ).await.map_err(|_| err("CONTROL_OWNER_MIGRATION_QUERY"))?;
        if !row.get::<_, bool>(0) {
            return Err(err("JOURNAL_OWNER_MISMATCH"));
        }
        Ok(false)
    }

    pub async fn allocate_baseline(&self, l: &Lease, f: &SnapshotRef) -> Result<Lease> {
        self.allocate_baseline_inner(l, f, None).await
    }

    /// Mutate the lease only if the resulting stamp is exactly the one sized
    /// by the caller. The comparison runs under the same locks as allocation.
    pub async fn allocate_baseline_checked(
        &self,
        l: &Lease,
        f: &SnapshotRef,
        expected: &BaselineStamp,
    ) -> Result<Lease> {
        self.allocate_baseline_inner(l, f, Some(expected)).await
    }

    async fn allocate_baseline_inner(
        &self,
        l: &Lease,
        f: &SnapshotRef,
        expected: Option<&BaselineStamp>,
    ) -> Result<Lease> {
        let expected_writer = expected.map(|stamp| i(stamp.writer_epoch)).transpose()?;
        let expected_generation = expected.map(|stamp| i(stamp.generation)).transpose()?;
        let expected_canonical = expected.map(|stamp| i(stamp.canonical_epoch)).transpose()?;
        let expected_sequence = expected.map(|stamp| i(stamp.journal_seq)).transpose()?;
        let client = self.client().await?;
        let result = client.query_opt(
            "WITH owned AS (
                SELECT chain_key FROM xone.chain_registry
                WHERE chain_key=$1 AND owner_service=$8 AND assignment_version=$9 FOR SHARE
             ), changed AS (
                UPDATE xone.chain_lease l
                SET writer_epoch=GREATEST(l.writer_epoch,$4::bigint+1),
                    online_generation=GREATEST(l.online_generation,$5::bigint)+1,
                    canonical_epoch=GREATEST(l.canonical_epoch,$6::bigint),
                    journal_seq=GREATEST(l.journal_seq,$7::bigint)
                FROM owned
                WHERE l.chain_key=owned.chain_key AND l.holder=$2
                  AND l.writer_epoch=$3 AND l.expires_at>clock_timestamp()
                  AND ($10::bigint IS NULL OR (
                       GREATEST(l.writer_epoch,$4::bigint+1)=$10
                       AND GREATEST(l.online_generation,$5::bigint)+1=$11::bigint
                       AND GREATEST(l.canonical_epoch,$6::bigint)=$12::bigint
                       AND GREATEST(l.journal_seq,$7::bigint)=$13::bigint))
                RETURNING l.*
             ), audit AS (
                INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch)
                SELECT chain_key,'BASELINE_ALLOCATED',holder,writer_epoch FROM changed
             )
             SELECT writer_epoch,(extract(epoch FROM expires_at)*1000)::bigint,
                    online_generation,canonical_epoch,journal_seq FROM changed",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?, &i(f.writer_epoch)?, &i(f.online_generation)?,
              &i(f.canonical_epoch)?, &i(f.journal_seq)?, &l.owner_service, &i(l.assignment)?,
              &expected_writer, &expected_generation, &expected_canonical, &expected_sequence],
        ).await;
        let row = self.write_result(&client, result, "CONTROL_LEASE_QUERY").await?;
        lease(row, &l.chain, &l.owner_service, l.assignment, &l.holder)
    }
    pub async fn project_committed(
        &self,
        lease: &Lease,
        topic: &str,
        floor: &JournalRecoveryFloor,
    ) -> Result<()> {
        floor.validate(lease)?;
        if floor.kind == "ONLINE_SCOPE_REVOKED" || floor.reference.writer_epoch != lease.writer_epoch {
            return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
        }
        self.committed_projection(lease, &floor.reference, Some((topic, floor))).await
    }

    #[cfg(test)]
    async fn committed(&self, l: &Lease, r: &SnapshotRef) -> Result<()> {
        self.committed_projection(l, r, None).await
    }

    async fn committed_projection(&self, l: &Lease, r: &SnapshotRef, floor: Option<(&str, &JournalRecoveryFloor)>) -> Result<()> {
        if r.block.chain_key != l.chain
            || r.owner_service != l.owner_service
            || r.owner_assignment_version != l.assignment
            || r.online_generation != l.generation
            || r.canonical_epoch != l.canonical_epoch
        {
            return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
        }
        let (floor_json, topic, topic_id) = recovery_floor::encode_projection(floor)?;
        let client = self.client().await?;
        let result = client.execute(
            "WITH owned AS (
                SELECT chain_key FROM xone.chain_registry
                WHERE chain_key=$1 AND owner_service=$7 AND assignment_version=$8 FOR SHARE
             )
             UPDATE xone.chain_lease l SET journal_seq=GREATEST(l.journal_seq,$6),
                journal_recovery_floor=CASE WHEN $9::text IS NOT NULL THEN $9::text::jsonb
                  WHEN $6 > l.journal_seq THEN NULL ELSE l.journal_recovery_floor END
             FROM owned
             WHERE l.chain_key=owned.chain_key AND l.holder=$2 AND l.writer_epoch=$3
               AND l.online_generation=$4 AND l.canonical_epoch=$5 AND l.expires_at>clock_timestamp()
               AND ($9::text IS NULL OR (
                 (l.journal_seq < $6 OR (l.journal_seq=$6 AND
                    (l.journal_recovery_floor IS NULL OR l.journal_recovery_floor=$9::text::jsonb)))
                 AND EXISTS (SELECT 1 FROM xone.chain_journal_binding b
                    WHERE b.chain_key=l.chain_key AND b.topic_name=$10 AND b.topic_id=$11::text::uuid)))",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?, &i(r.online_generation)?,
              &i(r.canonical_epoch)?, &i(r.journal_seq)?, &l.owner_service, &i(l.assignment)?,
              &floor_json, &topic, &topic_id],
        ).await;
        let changed = self.write_result(&client, result, "CONTROL_COMMIT_PROJECTION").await?;
        if changed != 1 {
            return Err(err("LEASE_EXPIRED_OR_FENCED"));
        }
        Ok(())
    }

    /// Project an exact, already committed Kafka revocation. The caller checks
    /// the immutable Unit against the committed predecessor on the bound topic.
    pub async fn project_revocation(
        &self,
        lease: &Lease,
        predecessor: &SnapshotRef,
        topic: &str,
        floor: &JournalRecoveryFloor,
    ) -> Result<()> {
        floor.validate(lease)?;
        let mut expected = predecessor.clone();
        expected.journal_seq = u64::try_from(revocation_next_sequence(lease, predecessor)?)
            .map_err(|_| err("CONTROL_VERSION_RANGE"))?;
        if floor.kind != "ONLINE_SCOPE_REVOKED" || floor.reference != expected {
            return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
        }
        self.commit_revocation_projection(lease, predecessor, Some((topic, floor))).await
    }

    #[cfg(test)]
    async fn commit_revocation(&self, l: &Lease, predecessor: &SnapshotRef) -> Result<()> {
        self.commit_revocation_projection(l, predecessor, None).await
    }

    async fn commit_revocation_projection(&self, l: &Lease, predecessor: &SnapshotRef, floor: Option<(&str, &JournalRecoveryFloor)>) -> Result<()> {
        let next = revocation_next_sequence(l, predecessor)?;
        let (floor_json, topic, topic_id) = recovery_floor::encode_projection(floor)?;
        let client = self.client().await?;
        let result = client
            .execute(
                "WITH owned AS (
                    SELECT chain_key FROM xone.chain_registry
                    WHERE chain_key=$1 AND owner_service=$6 AND assignment_version=$7 FOR SHARE
                 )
                 UPDATE xone.chain_lease l SET journal_seq=$9,
                   journal_recovery_floor=CASE WHEN $10::text IS NOT NULL THEN $10::text::jsonb
                     WHEN $9 > l.journal_seq THEN NULL ELSE l.journal_recovery_floor END
                 FROM owned
                 WHERE l.chain_key=owned.chain_key AND l.holder=$2 AND l.writer_epoch=$3
                   AND l.online_generation=$4 AND l.canonical_epoch=$5
                   AND l.expires_at>clock_timestamp() AND l.journal_seq IN ($8,$9)
                   AND ($10::text IS NULL OR (
                     (l.journal_seq=$8 OR l.journal_recovery_floor IS NULL OR l.journal_recovery_floor=$10::text::jsonb)
                     AND EXISTS (SELECT 1 FROM xone.chain_journal_binding b
                        WHERE b.chain_key=l.chain_key AND b.topic_name=$11 AND b.topic_id=$12::text::uuid)))",
                &[
                    &l.chain,
                    &l.holder,
                    &i(l.writer_epoch)?,
                    &i(l.generation)?,
                    &i(l.canonical_epoch)?,
                    &l.owner_service,
                    &i(l.assignment)?,
                    &i(predecessor.journal_seq)?,
                    &next,
                    &floor_json,
                    &topic,
                    &topic_id,
                ],
            )
            .await;
        let changed = self.write_result(&client, result, "CONTROL_COMMIT_PROJECTION").await?;
        if changed != 1 {
            return Err(err("CONTROL_SCOPE_FENCE_CHANGED"));
        }
        Ok(())
    }

    pub async fn release(&self, l: &Lease) -> Result<()> {
        let client = self.client().await?;
        let result = client.execute(
            "UPDATE xone.chain_lease SET expires_at=clock_timestamp()
             WHERE chain_key=$1 AND holder=$2 AND writer_epoch=$3",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?],
        ).await;
        self.write_result(&client, result, "CONTROL_RELEASE").await?;
        Ok(())
    }
}

fn revocation_next_sequence(l: &Lease, predecessor: &SnapshotRef) -> Result<i64> {
    if predecessor.block.chain_key != l.chain
        || predecessor.owner_service != l.owner_service
        || predecessor.owner_assignment_version != l.assignment
        || predecessor.journal_seq == 0
        || !(1..=l.writer_epoch).contains(&predecessor.writer_epoch)
        || !(1..=l.generation).contains(&predecessor.online_generation)
        || !(1..=l.canonical_epoch).contains(&predecessor.canonical_epoch)
    {
        return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
    }
    i(predecessor
        .journal_seq
        .checked_add(1)
        .ok_or_else(|| err("CONTROL_VERSION_RANGE"))?)
}

pub struct OwnerFence<'a> {
    pub chain_key: &'a str,
    pub owner_service: &'a str,
    pub assignment: u64,
    pub generation: u64,
    pub canonical_epoch: u64,
    pub journal_seq: Option<u64>,
}
impl Postgres {
    /// Read the real registry and lease namespace, never only a cached deadline.
    pub async fn check_scope_authority(
        &self,
        l: &Lease,
        expected: OwnerFence<'_>,
        remaining: u64,
    ) -> Result<()> {
        if l.chain != expected.chain_key
            || l.owner_service != expected.owner_service
            || l.assignment != expected.assignment
            || l.generation != expected.generation
            || l.canonical_epoch != expected.canonical_epoch
        {
            return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
        }
        let authorized = self.query_authority(
            "SELECT 1 FROM xone.chain_lease l JOIN xone.chain_registry r ON r.chain_key=l.chain_key
             WHERE l.chain_key=$1 AND l.holder=$2 AND l.writer_epoch=$3
               AND l.online_generation=$4 AND l.canonical_epoch=$5
               AND r.owner_service=$6 AND r.assignment_version=$7
               AND l.expires_at>clock_timestamp()+$8::bigint*interval '1 millisecond'
               AND ($9::bigint IS NULL OR l.journal_seq=$9)",
            &[&l.chain, &l.holder, &i(l.writer_epoch)?, &i(expected.generation)?,
              &i(expected.canonical_epoch)?, &expected.owner_service, &i(expected.assignment)?,
              &i(remaining)?, &expected.journal_seq.map(i).transpose()?],
            "CONTROL_UNAVAILABLE",
        ).await?;
        if !authorized {
            return Err(err("CONTROL_SCOPE_FENCE_CHANGED"));
        }
        Ok(())
    }
    pub async fn check_owner_fence(
        &self,
        l: &Lease,
        expected: &SnapshotRef,
        remaining: u64,
    ) -> Result<()> {
        self.check_scope_authority(
            l,
            OwnerFence {
                chain_key: &expected.block.chain_key,
                owner_service: &expected.owner_service,
                assignment: expected.owner_assignment_version,
                generation: expected.online_generation,
                canonical_epoch: expected.canonical_epoch,
                journal_seq: None,
            },
            remaining,
        )
        .await
    }

    /// Authorize only the next revocation of the caller-verified Kafka
    /// predecessor, under the active lease's exact authority.
    pub async fn check_revocation_authority(
        &self,
        l: &Lease,
        predecessor: &SnapshotRef,
        remaining: u64,
    ) -> Result<()> {
        revocation_next_sequence(l, predecessor)?;
        self.check_scope_authority(
            l,
            OwnerFence {
                chain_key: &l.chain,
                owner_service: &l.owner_service,
                assignment: l.assignment,
                generation: l.generation,
                canonical_epoch: l.canonical_epoch,
                journal_seq: Some(predecessor.journal_seq),
            },
            remaining,
        )
        .await
    }

    pub async fn check_committed_reference(&self, l: &Lease, r: &SnapshotRef) -> Result<()> {
        if r.writer_epoch != l.writer_epoch {
            return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
        }
        self.check_scope_authority(
            l,
            OwnerFence {
                chain_key: &r.block.chain_key,
                owner_service: &r.owner_service,
                assignment: r.owner_assignment_version,
                generation: r.online_generation,
                canonical_epoch: r.canonical_epoch,
                journal_seq: Some(r.journal_seq),
            },
            0,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_domain::BlockRef;

    fn isolated_dsn() -> String {
        let path = std::env::var("XONE_AUTHORITY_TEST_DSN_FILE").expect("isolated PG DSN required");
        std::fs::read_to_string(path).unwrap().trim().to_owned()
    }

    async fn commit_fixture(pg: &Postgres, chain: &str) -> (Lease, SnapshotRef) {
        let owner = "chain-parser-rust";
        pg.project(chain, owner, 1, "test-hash", "test-release").await.unwrap();
        let lease = pg.acquire(chain, owner, 1, "before-assignment", 120_000).await.unwrap();
        pg.check(&lease, 1_000).await.unwrap();
        let mut reference = SnapshotRef {
            block: BlockRef {
                chain_key: chain.into(), number_or_slot: 1, hash: String::new(),
                parent_hash: String::new(), timestamp_ms: 1,
            },
            canonical_epoch: lease.canonical_epoch,
            journal_seq: lease.journal_seq,
            schema_version: 1,
            adapter_set_hash: String::new(),
            online_generation: lease.generation,
            scope_hash: String::new(),
            writer_epoch: lease.writer_epoch,
            owner_service: owner.into(),
            owner_assignment_version: 1,
        };
        let lease = pg.allocate_baseline(&lease, &reference).await.unwrap();
        reference.writer_epoch = lease.writer_epoch;
        reference.online_generation = lease.generation;
        reference.journal_seq = lease.journal_seq + 1;
        pg.check_owner_fence(&lease, &reference, 0).await.unwrap();
        pg.committed(&lease, &reference).await.unwrap();
        pg.check_committed_reference(&lease, &reference).await.unwrap();
        (lease, reference)
    }

    #[tokio::test]
    #[ignore = "requires the isolated authority PostgreSQL schema"]
    async fn baseline_allocation_commits_only_the_exact_preflight_stamp() {
        let pg = Postgres::open(&isolated_dsn(), true, Path::new("."))
            .await
            .unwrap();
        let chain = format!("solana:control-baseline-stamp-{}", std::process::id());
        let (lease, mut floor) = commit_fixture(&pg, &chain).await;
        assert!(lease.journal_seq < floor.journal_seq);
        floor.writer_epoch = 0;
        floor.canonical_epoch += 1;
        let expected = BaselineStamp::preview(&lease, &floor).unwrap();
        assert_eq!(expected.journal_seq, floor.journal_seq);
        assert_eq!(expected.writer_epoch, lease.writer_epoch);
        assert_eq!(expected.canonical_epoch, floor.canonical_epoch);

        let mut wrong = expected;
        wrong.journal_seq += 1;
        assert_eq!(
            pg.allocate_baseline_checked(&lease, &floor, &wrong)
                .await
                .unwrap_err()
                .0,
            "LEASE_NOT_OWNED"
        );
        let actual = pg
            .allocate_baseline_checked(&lease, &floor, &expected)
            .await
            .unwrap();
        assert_eq!(actual.writer_epoch, expected.writer_epoch);
        assert_eq!(actual.generation, expected.generation);
        assert_eq!(actual.canonical_epoch, expected.canonical_epoch);
        assert_eq!(actual.journal_seq, expected.journal_seq);
        // The holder and writer are still current, but the generation changed.
        assert_eq!(
            pg.allocate_baseline_checked(&lease, &floor, &expected)
                .await
                .unwrap_err()
                .0,
            "LEASE_NOT_OWNED"
        );
        let current = pg.renew(&actual, 120_000).await.unwrap();
        assert_eq!(current.generation, expected.generation);
        assert_eq!(current.journal_seq, expected.journal_seq);
        pg.release(&current).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the isolated authority PostgreSQL schema"]
    async fn revocation_projects_only_the_exact_predecessor_under_current_lease() {
        let pg = Postgres::open(&isolated_dsn(), true, Path::new("."))
            .await
            .unwrap();
        let chain = format!("solana:control-revocation-{}", std::process::id());
        let (old, predecessor) = commit_fixture(&pg, &chain).await;
        let active = pg.allocate_baseline(&old, &predecessor).await.unwrap();
        assert!(active.generation > predecessor.online_generation);
        assert_eq!(active.journal_seq, predecessor.journal_seq);
        assert_eq!(
            pg.check_owner_fence(&active, &predecessor, 0)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_MISMATCH"
        );
        assert_eq!(
            pg.check_revocation_authority(&old, &predecessor, 0)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        assert_eq!(
            pg.commit_revocation(&old, &predecessor).await.unwrap_err().0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        pg.check_revocation_authority(&active, &predecessor, 1_000)
            .await
            .unwrap();
        let mut wrong = predecessor.clone();
        wrong.owner_assignment_version += 1;
        assert_eq!(
            pg.check_revocation_authority(&active, &wrong, 0)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_MISMATCH"
        );
        wrong = predecessor.clone();
        wrong.journal_seq += 1;
        assert_eq!(
            pg.check_revocation_authority(&active, &wrong, 0)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        assert_eq!(
            pg.commit_revocation(&active, &wrong).await.unwrap_err().0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );

        pg.commit_revocation(&active, &predecessor).await.unwrap();
        pg.commit_revocation(&active, &predecessor).await.unwrap();
        assert_eq!(
            pg.check_revocation_authority(&active, &predecessor, 0)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        let projected = pg.renew(&active, 120_000).await.unwrap();
        assert_eq!(projected.journal_seq, predecessor.journal_seq + 1);
        assert_eq!(projected.generation, active.generation);
        assert_eq!(projected.canonical_epoch, active.canonical_epoch);
        assert_eq!(projected.writer_epoch, active.writer_epoch);

        let mut later = predecessor.clone();
        later.writer_epoch = active.writer_epoch;
        later.online_generation = active.generation;
        later.canonical_epoch = active.canonical_epoch;
        later.journal_seq += 2;
        pg.committed(&active, &later).await.unwrap();
        assert_eq!(
            pg.commit_revocation(&active, &predecessor)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        pg.check_committed_reference(&active, &later).await.unwrap();
        pg.release(&active).await.unwrap();
    }

    async fn terminate_fixture_client(admin: &Client, closed: &Client) {
        // Match the exact backend. The observer cannot terminate itself or a
        // different database session reusing the same process ID.
        let backend = closed
            .query_one(
                "SELECT pid, backend_start::text FROM pg_stat_activity WHERE pid=pg_backend_pid()",
                &[],
            )
            .await
            .unwrap();
        let pid: i32 = backend.get(0);
        let started: String = backend.get(1);
        let terminated = admin
            .query_one(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity
                 WHERE pid=$1 AND backend_start::text=$2 AND pid<>pg_backend_pid()
                   AND datname=current_database() AND usename=current_user",
                &[&pid, &started],
            )
            .await
            .unwrap();
        assert!(terminated.get::<_, bool>(0));
        tokio::time::timeout(CONNECT_TIMEOUT, async {
            while !closed.is_closed() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("terminated backend must close the original client");
    }

    #[tokio::test]
    #[ignore = "requires isolated PostgreSQL with certificate authentication"]
    async fn reconnect_preserves_verified_postgres_tls() {
        let path = std::env::var_os("XONE_AUTHORITY_TLS_TEST_DSN_FILE")
            .map(std::path::PathBuf::from)
            .expect("isolated TLS PG DSN required");
        let secret_dir = path.parent().expect("isolated TLS PG secret directory required");
        let dsn = std::fs::read_to_string(&path).expect("isolated TLS PG secret required");
        let pg = Postgres::open(dsn.trim(), false, secret_dir).await.unwrap();
        let observer = Postgres::open(dsn.trim(), false, secret_dir).await.unwrap();
        let chain = format!("solana:control-reconnect-tls-{}", std::process::id());
        let (lease, reference) = commit_fixture(&pg, &chain).await;

        async fn assert_peer_certificate(client: &Client) {
            let row = client
                .query_one(
                    "SELECT ssl AND client_dn IS NOT NULL FROM pg_stat_ssl WHERE pid=pg_backend_pid()",
                    &[],
                )
                .await
                .unwrap();
            assert!(row.get::<_, bool>(0));
        }

        let closed = pg.client().await.unwrap();
        assert_peer_certificate(&closed).await;
        let admin = observer.client().await.unwrap();
        terminate_fixture_client(&admin, &closed).await;
        pg.check_committed_reference(&lease, &reference).await.unwrap();
        let next = pg.client().await.unwrap();
        assert!(!Arc::ptr_eq(&next, &closed));
        assert_peer_certificate(&next).await;
        pg.release(&lease).await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires the isolated authority PostgreSQL schema"]
    async fn reassignment_fences_rust_lease_before_expiry() {
        let pg = Postgres::open(&isolated_dsn(), true, Path::new(".")).await.unwrap();
        let chain = format!("solana:control-assignment-{}", std::process::id());
        let owner = "chain-parser-rust";
        let (lease, mut reference) = commit_fixture(&pg, &chain).await;
        assert!(pg.standby_permitted(&chain, owner, 1, "standby").await.unwrap());
        assert!(!pg.standby_permitted(&chain, owner, 1, &lease.holder).await.unwrap());
        assert!(!pg.standby_permitted(&chain, owner, 2, "standby").await.unwrap());
        let audit = pg.client().await.unwrap().query_one(
            "SELECT xone.migrate_owner_assignment($1,$2,$3,$2,$4,$5,$6)",
            &[&chain, &owner, &1i64, &2i64, &"new-hash", &"next-release"],
        ).await.unwrap();
        assert!(audit.get::<_, i64>(0) > 0);
        assert!(!pg.standby_permitted(&chain, owner, 1, "standby").await.unwrap());
        assert_eq!(pg.check(&lease, 0).await.unwrap_err().0, "LEASE_EXPIRED_OR_FENCED");
        assert_eq!(pg.renew(&lease, 120_000).await.unwrap_err().0, "LEASE_NOT_OWNED");
        assert_eq!(pg.allocate_baseline(&lease, &reference).await.unwrap_err().0, "LEASE_NOT_OWNED");
        assert_eq!(pg.check_owner_fence(&lease, &reference, 0).await.unwrap_err().0, "CONTROL_SCOPE_FENCE_CHANGED");
        reference.journal_seq += 1;
        assert_eq!(pg.committed(&lease, &reference).await.unwrap_err().0, "LEASE_EXPIRED_OR_FENCED");
        pg.release(&lease).await.unwrap();
        let next = pg.acquire(&chain, owner, 2, "after-assignment", 120_000).await.unwrap();
        assert_eq!(next.assignment, 2);
        assert_eq!(next.journal_seq, reference.journal_seq - 1);
        assert!(next.writer_epoch > lease.writer_epoch);
        assert!(!pg.check_journal_assignment(&next, &reference).await.unwrap());
        pg.check(&next, 0).await.unwrap();
        pg.release(&next).await.unwrap();
        assert!(!pg.standby_permitted(&chain, owner, 2, "standby").await.unwrap());
    }

    #[tokio::test]
    #[ignore = "requires the isolated authority PostgreSQL schema"]
    async fn read_only_control_session_fences_and_reconnects_without_resending_sql() {
        let dsn = isolated_dsn();
        let pg = Postgres::open(&dsn, true, Path::new(".")).await.unwrap();
        let observer = Postgres::open(&dsn, true, Path::new(".")).await.unwrap();
        let admin = observer.client().await.unwrap();
        let chain = format!("solana:control-read-only-{}", std::process::id());
        let (lease, reference) = commit_fixture(&pg, &chain).await;

        // The same SQL session remains connected while its role becomes read
        // only. The database still exposes the exact, unexpired lease.
        let old = pg.client().await.unwrap();
        old.batch_execute("SET default_transaction_read_only=on").await.unwrap();
        let row = old
            .query_one("SELECT journal_seq FROM xone.chain_lease WHERE chain_key=$1", &[&chain])
            .await
            .unwrap();
        assert_eq!(row.get::<_, i64>(0), i(reference.journal_seq).unwrap());
        assert_eq!(pg.check(&lease, 0).await.unwrap_err().0, "LEASE_EXPIRED_OR_FENCED");
        assert!(!old.is_closed());
        pg.check(&lease, 0).await.unwrap();
        let first = pg.client().await.unwrap();
        assert!(!Arc::ptr_eq(&first, &old));

        first.batch_execute("SET default_transaction_read_only=on").await.unwrap();
        assert_eq!(
            pg.check_committed_reference(&lease, &reference).await.unwrap_err().0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        pg.check_committed_reference(&lease, &reference).await.unwrap();
        let second = pg.client().await.unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        pg.retire_if_current(&old).await;
        assert!(Arc::ptr_eq(&pg.client().await.unwrap(), &second));

        let audit_count = |client: Arc<Client>, chain: String| async move {
            client.query_one(
                "SELECT count(*) FROM xone.control_audit WHERE chain_key=$1 AND event='BASELINE_ALLOCATED'",
                &[&chain],
            ).await.unwrap().get::<_, i64>(0)
        };
        let before = audit_count(admin.clone(), chain.clone()).await;
        second.batch_execute("SET default_transaction_read_only=on").await.unwrap();
        assert_eq!(
            pg.allocate_baseline(&lease, &reference).await.unwrap_err().0,
            "CONTROL_LEASE_QUERY"
        );
        assert_eq!(audit_count(admin.clone(), chain.clone()).await, before);
        pg.check_committed_reference(&lease, &reference).await.unwrap();
        assert!(!Arc::ptr_eq(&pg.client().await.unwrap(), &second));
        let next = pg.allocate_baseline(&lease, &reference).await.unwrap();
        assert_eq!(next.generation, lease.generation + 1);
        assert_eq!(audit_count(admin, chain).await, before + 1);
        pg.release(&next).await.unwrap();

        if let Some(path) = std::env::var_os("XONE_AUTHORITY_TEST_STANDBY_DSN_FILE") {
            let standby = std::fs::read_to_string(path).expect("isolated standby PG DSN required");
            // Prove this endpoint is reachable and is a real hot standby
            // before checking that the control client refuses to adopt it.
            let mut unrestricted = standby.trim().parse::<tokio_postgres::Config>().unwrap();
            unrestricted.target_session_attrs(tokio_postgres::config::TargetSessionAttrs::Any);
            let (client, connection) = tokio::time::timeout(CONNECT_TIMEOUT, unrestricted.connect(NoTls))
                .await.unwrap().unwrap();
            tokio::spawn(connection);
            assert!(client.query_one("SELECT pg_catalog.pg_is_in_recovery()", &[]).await.unwrap().get::<_, bool>(0));
            assert!(matches!(
                Postgres::open(standby.trim(), true, Path::new(".")).await,
                Err(error) if error.0 == "CONTROL_CONNECT"
            ));
        }
    }

    #[tokio::test]
    #[ignore = "requires the isolated authority PostgreSQL schema"]
    async fn reconnect_preserves_committed_reference_and_owner_fence() {
        let dsn = isolated_dsn();
        let pg = Postgres::open(&dsn, true, Path::new(".")).await.unwrap();
        let observer = Postgres::open(&dsn, true, Path::new(".")).await.unwrap();
        let admin = observer.client().await.unwrap();
        let chain = format!("solana:control-reconnect-{}", std::process::id());
        let owner = "chain-parser-rust";
        let (lease, mut reference) = commit_fixture(&pg, &chain).await;

        let closed = pg.client().await.unwrap();
        terminate_fixture_client(&admin, &closed).await;

        let (handshake_started, started) = tokio::sync::oneshot::channel();
        let (allow_handshake, allowed) = tokio::sync::oneshot::channel();
        let caller = pg.clone();
        let abandoned = tokio::spawn(async move {
            caller
                .client_with(|config| async move {
                    handshake_started.send(()).unwrap();
                    allowed.await.unwrap();
                    Postgres::connect(&config).await
                })
                .await
        });
        tokio::time::timeout(CONNECT_TIMEOUT, started)
            .await
            .expect("reconnect did not start")
            .unwrap();
        // Abort the original wait exactly while the connection task is pending.
        abandoned.abort();
        assert!(matches!(abandoned.await, Err(error) if error.is_cancelled()));

        let peer = pg.clone();
        let (first, (), read, check, second) = tokio::join!(
            biased;
            peer.client_with(|_| async { panic!("replacement handshake is already in flight") }),
            async { allow_handshake.send(()).unwrap() },
            pg.check_committed_reference(&lease, &reference),
            peer.check(&lease, 0),
            pg.client(),
        );
        read.unwrap();
        check.unwrap();
        let mut wrong_writer = reference.clone();
        wrong_writer.writer_epoch += 1;
        assert_eq!(
            pg.check_committed_reference(&lease, &wrong_writer)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_MISMATCH"
        );
        let first = first.unwrap();
        assert!(!Arc::ptr_eq(&first, &closed));
        assert!(Arc::ptr_eq(&first, &second.unwrap()));

        let audit = admin
            .query_one(
                "SELECT xone.migrate_owner_assignment($1,$2,$3,$2,$4,$5,$6)",
                &[&chain, &owner, &1i64, &2i64, &"new-hash", &"next-release"],
            )
            .await
            .unwrap();
        assert!(audit.get::<_, i64>(0) > 0);
        let new = observer
            .acquire(&chain, owner, 2, "after-reconnect", 120_000)
            .await
            .unwrap();
        assert!(new.writer_epoch > lease.writer_epoch);
        assert_eq!(new.journal_seq, reference.journal_seq);
        assert_eq!(
            pg.project(&chain, owner, 1, "test-hash", "test-release")
                .await
                .unwrap_err()
                .0,
            "CONTROL_OWNER_ASSIGNMENT_MISMATCH"
        );
        assert_eq!(
            pg.renew(&lease, 120_000).await.unwrap_err().0,
            "LEASE_NOT_OWNED"
        );
        assert_eq!(
            pg.check_committed_reference(&lease, &reference)
                .await
                .unwrap_err()
                .0,
            "CONTROL_SCOPE_FENCE_CHANGED"
        );
        reference.journal_seq += 1;
        assert_eq!(
            pg.committed(&lease, &reference).await.unwrap_err().0,
            "LEASE_EXPIRED_OR_FENCED"
        );
        pg.release(&lease).await.unwrap();
        observer.check(&new, 0).await.unwrap();
        observer.release(&new).await.unwrap();
    }
}

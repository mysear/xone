-- Runtime owner data is a projection of validated configuration, not a second policy source.
CREATE SCHEMA IF NOT EXISTS xone;
CREATE SEQUENCE IF NOT EXISTS xone.writer_epoch_sequence AS bigint MINVALUE 1;
CREATE TABLE IF NOT EXISTS xone.chain_registry (
 chain_key text PRIMARY KEY,
 owner_service text NOT NULL CHECK(owner_service IN ('chain-parser-go','chain-parser-rust')),
 assignment_version bigint NOT NULL CHECK(assignment_version>0),
 config_public_hash text NOT NULL,
 config_release text NOT NULL
);
CREATE TABLE IF NOT EXISTS xone.chain_lease (
 chain_key text PRIMARY KEY REFERENCES xone.chain_registry(chain_key),
 holder text NOT NULL,
 writer_epoch bigint NOT NULL CHECK(writer_epoch>0),
 expires_at timestamptz NOT NULL,
 online_generation bigint NOT NULL DEFAULT 0,
 canonical_epoch bigint NOT NULL DEFAULT 1,
 journal_seq bigint NOT NULL DEFAULT 0
);
-- Writers install recovery evidence alongside the exact committed sequence.
-- Older rows keep NULL until a new publication supplies that evidence.
ALTER TABLE xone.chain_lease
 ADD COLUMN IF NOT EXISTS journal_recovery_floor jsonb;
CREATE TABLE IF NOT EXISTS xone.control_audit (
 id bigserial PRIMARY KEY,
 chain_key text NOT NULL,
 event text NOT NULL,
 holder text NOT NULL,
 writer_epoch bigint NOT NULL,
 details jsonb NOT NULL DEFAULT '{}',
 created_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE IF NOT EXISTS xone.chain_journal_binding (
 chain_key text PRIMARY KEY REFERENCES xone.chain_registry(chain_key),
 topic_name text COLLATE "C" NOT NULL CHECK(topic_name ~ '^[A-Za-z0-9._-]{1,249}$' AND topic_name NOT IN ('.','..')),
 topic_id uuid NOT NULL CHECK(topic_id <> '00000000-0000-0000-0000-000000000000'::uuid)
);

-- The caller proves first-use eligibility independently from the broker read.
-- Normal writers can initialize or compare, but cannot replace a binding.
-- Grant EXECUTE to Parser writer roles without granting table mutation.
CREATE OR REPLACE FUNCTION xone.bind_journal_topic(
 target_chain text, target_owner text, target_assignment bigint, target_holder text,
 target_writer_epoch bigint, target_name text, target_id uuid, allow_initialize boolean
) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, xone, pg_temp AS $$
DECLARE
 lease_expires_at timestamptz;
 bound_name text;
 bound_id uuid;
 binding_exists boolean;
BEGIN
 IF target_name IS NULL OR target_name COLLATE "C" !~ '^[A-Za-z0-9._-]{1,249}$'
    OR target_name COLLATE "C" IN ('.','..') OR target_id IS NULL
    OR target_id = '00000000-0000-0000-0000-000000000000'::uuid THEN
  RETURN 'JOURNAL_TOPIC_BINDING_INVALID';
 END IF;

 -- Match the lock order of owner-assignment migration.
 PERFORM 1 FROM xone.chain_registry r
 WHERE r.chain_key=target_chain AND r.owner_service=target_owner
   AND r.assignment_version=target_assignment FOR SHARE;
 IF NOT FOUND THEN
  RETURN 'LEASE_EXPIRED_OR_FENCED';
 END IF;
 SELECT l.expires_at INTO lease_expires_at FROM xone.chain_lease l
 WHERE l.chain_key=target_chain AND l.holder=target_holder
   AND l.writer_epoch=target_writer_epoch FOR UPDATE;
 IF NOT FOUND THEN
  RETURN 'LEASE_EXPIRED_OR_FENCED';
 END IF;

 SELECT b.topic_name,b.topic_id INTO bound_name,bound_id
 FROM xone.chain_journal_binding b WHERE b.chain_key=target_chain FOR SHARE;
 binding_exists := FOUND;
 IF lease_expires_at <= clock_timestamp() THEN
  RETURN 'LEASE_EXPIRED_OR_FENCED';
 END IF;
 IF binding_exists THEN
  IF bound_name COLLATE "C" IS DISTINCT FROM target_name OR bound_id IS DISTINCT FROM target_id THEN
   RETURN 'JOURNAL_TOPIC_ID_CHANGED';
  END IF;
  RETURN 'OK';
 END IF;
 IF allow_initialize IS NOT TRUE THEN
  RETURN 'JOURNAL_TOPIC_BINDING_UNPROVEN';
 END IF;

 INSERT INTO xone.chain_journal_binding(chain_key,topic_name,topic_id)
 VALUES(target_chain,target_name,target_id);
 INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch,details)
 VALUES(target_chain,'JOURNAL_TOPIC_BOUND',target_holder,target_writer_epoch,
        jsonb_build_object('topicName',target_name,'topicId',target_id,'assignmentVersion',target_assignment));
 RETURN 'OK';
END;
$$;

REVOKE EXECUTE ON FUNCTION xone.bind_journal_topic(text,text,bigint,text,bigint,text,uuid,boolean) FROM PUBLIC;

CREATE TABLE IF NOT EXISTS xone.owner_assignment_migration (
 chain_key text NOT NULL REFERENCES xone.chain_registry(chain_key),
 old_owner text NOT NULL CHECK(old_owner IN ('chain-parser-go','chain-parser-rust')),
 old_version bigint NOT NULL CHECK(old_version>0),
 new_owner text NOT NULL CHECK(new_owner IN ('chain-parser-go','chain-parser-rust')),
 new_version bigint NOT NULL CHECK(new_version-old_version=1),
 audit_id bigint NOT NULL UNIQUE REFERENCES xone.control_audit(id),
 PRIMARY KEY(chain_key,new_version)
);

-- Run the migration with the owner and configuration identity from the
-- validated deployment. Parsers still project their own configuration.
CREATE OR REPLACE FUNCTION xone.migrate_owner_assignment(
 target_chain text, expected_owner text, expected_version bigint,
 next_owner text, next_version bigint, next_config_hash text, next_release text
) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE
 current_row xone.chain_registry%ROWTYPE;
 previous_writer bigint;
 audit_record bigint;
BEGIN
 SELECT * INTO current_row
 FROM xone.chain_registry WHERE chain_key=target_chain FOR UPDATE;
 IF NOT FOUND OR current_row.owner_service IS DISTINCT FROM expected_owner
    OR current_row.assignment_version IS DISTINCT FROM expected_version THEN
  RAISE EXCEPTION 'CONTROL_OWNER_ASSIGNMENT_MISMATCH';
 END IF;
 IF next_version IS NULL OR next_version-expected_version<>1
    OR next_config_hash IS NULL OR next_config_hash=''
    OR next_release IS NULL OR next_release='' THEN
  RAISE EXCEPTION 'CONTROL_OWNER_MIGRATION_INVALID';
 END IF;

 SELECT writer_epoch INTO previous_writer
 FROM xone.chain_lease WHERE chain_key=target_chain FOR UPDATE;
 INSERT INTO xone.control_audit(chain_key,event,holder,writer_epoch,details)
 VALUES(target_chain,'OWNER_ASSIGNMENT_CHANGED',current_user,COALESCE(previous_writer,0),
        jsonb_build_object('oldOwner',expected_owner,'oldVersion',expected_version,
                           'newOwner',next_owner,'newVersion',next_version,
                           'oldConfigHash',current_row.config_public_hash,'newConfigHash',next_config_hash,
                           'oldRelease',current_row.config_release,'newRelease',next_release))
 RETURNING id INTO audit_record;
 INSERT INTO xone.owner_assignment_migration
  (chain_key,old_owner,old_version,new_owner,new_version,audit_id)
 VALUES(target_chain,expected_owner,expected_version,next_owner,next_version,audit_record);
 UPDATE xone.chain_registry
 SET owner_service=next_owner,assignment_version=next_version,
     config_public_hash=next_config_hash,config_release=next_release
 WHERE chain_key=target_chain;
 UPDATE xone.chain_lease SET expires_at=clock_timestamp() WHERE chain_key=target_chain;
 RETURN audit_record;
END;
$$;

REVOKE EXECUTE ON FUNCTION xone.migrate_owner_assignment(text,text,bigint,text,bigint,text,text) FROM PUBLIC;

CREATE OR REPLACE FUNCTION xone.owner_assignment_precedes(
 target_chain text, historical_owner text, historical_version bigint,
 active_owner text, active_version bigint
) RETURNS boolean
LANGUAGE sql STABLE AS $$
 WITH RECURSIVE lineage(owner_service, version) AS (
  SELECT historical_owner, historical_version WHERE historical_version<active_version
  UNION ALL
  SELECT m.new_owner,m.new_version
  FROM lineage l JOIN xone.owner_assignment_migration m
    ON m.chain_key=target_chain AND m.old_version=l.version AND m.old_owner=l.owner_service
  WHERE m.new_version<=active_version
 )
 SELECT EXISTS (
  SELECT 1 FROM lineage l JOIN xone.chain_registry r ON r.chain_key=target_chain
  WHERE l.owner_service=active_owner AND l.version=active_version
    AND r.owner_service=active_owner AND r.assignment_version=active_version
 );
$$;

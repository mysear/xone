"""Exercise Go owner cold rejection and same-KV recovery after real Kafka retention."""

import base64
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import sys
import tempfile
import time
import unittest


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT
from infrastructure import Infrastructure, PG, command
from parser_build_manifest import file_identity
from parser_tls_process import origin
from r01_r04_recovery_process import expire_owner_cursor, topic_offset
from r01_public_catalog_solana_process import read_http
from r04_solana_head_first_recovery import running
from reorg_smoke import Chain
import test_parser_field_takeover_process as takeover
from test_parser_field_process import fixture_endpoint
from test_parser_standby_process import recent_status_errors


CHAIN, TOPIC = takeover.CHAIN, takeover.TOPIC
COLD_ID = 'r46-empty-local-owner'
GUARD = 'JOURNAL_COMMITTED_FLOOR_MISSING'
COUNTERS = ('online_generation', 'canonical_epoch', 'journal_seq')


def topic_identity(infra):
    response = infra.kafka_command(['kafka-topics.sh', '--bootstrap-server', infra.broker, '--describe', '--topic', TOPIC])
    rows = re.findall(r'\bTopicId:\s+([A-Za-z0-9_-]{22})(?=\s|$)', response)
    if len(rows) != 1:
        raise RuntimeError('local Kafka did not report one exact topic ID')
    identity = base64.b64decode(rows[0] + '==', altchars=b'-_', validate=True)
    if len(identity) != 16 or not any(identity):
        raise RuntimeError('local Kafka returned an invalid topic ID')
    return identity.hex()


def watermark(infra):
    return dict(topic_id=topic_identity(infra), earliest=topic_offset(infra, 'earliest', topic=TOPIC),
                latest=topic_offset(infra, 'latest', topic=TOPIC))


def lease_projection(infra):
    sql = """SELECT json_build_object('holder', l.holder, 'writer_epoch', l.writer_epoch,
      'expired', l.expires_at <= clock_timestamp(), 'online_generation', l.online_generation,
      'canonical_epoch', l.canonical_epoch, 'journal_seq', l.journal_seq,
      'cold_acquires', (SELECT count(*) FROM xone.control_audit WHERE chain_key = l.chain_key
        AND holder = :'cold_holder' AND event = 'LEASE_ACQUIRED'))
      FROM xone.chain_lease l WHERE l.chain_key = :'chain';"""
    flags = ['-XAt', '-U', 'xone_test', '-d', 'postgres', '-v', 'ON_ERROR_STOP=1',
             '-v', f'chain={CHAIN}', '-v', f'cold_holder={COLD_ID}']
    if infra.pg_container:
        result = infra.docker(['exec', '-i', infra.pg_container, 'psql', *flags], input=sql, timeout=8)
    else:
        result = command([PG / 'psql', '-h', '127.0.0.1', '-p', infra.pgport, *flags], input=sql, timeout=8)
    return json.loads(result)


def expired_lease(infra):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        row = lease_projection(infra)
        if row['expired']:
            return row
        time.sleep(0.2)
    raise RuntimeError('disposable owner lease did not expire')


def owner_routes(url, token):
    base = f'{url}/internal/chains/{CHAIN}'
    sampled = {}
    for route in ('status', 'baseline', 'bootstrap'):
        reply = read_http(f'{base}/{route}', token, timeout=0.5)
        body = reply.get('body', {})
        sampled[route] = dict(http_status=reply['http_status'], ready=body.get('ready'),
                              reference=body.get('snapshot_ref') or body.get('reference'),
                              body_sha256=reply.get('body_sha256'))
    return sampled


def keep_log(path, output, token, dsn):
    with path.open('rb') as stream:
        stream.seek(max(0, path.stat().st_size - (128 << 10)))
        tail = stream.read(128 << 10)
    for secret in (token.encode(), dsn):
        if secret:
            tail = tail.replace(secret, b'[redacted fixture credential]')
    output.write_bytes(tail)


@unittest.skipUnless(os.environ.get('XONE_PARSER_KAFKA_LOSS_TEST') == '1', 'opt in to isolated Kafka retention acceptance')
class ParserKafkaLossProcessTests(unittest.TestCase):
    def test_go_cold_owner_fails_closed_but_same_kv_recovers_after_full_retention(self):
        binary = Path(os.environ['XONE_KAFKA_LOSS_GO_PARSER']).resolve(strict=True)
        auditor = Path(os.environ['XONE_KAFKA_LOSS_SOURCE_EVIDENCE']).resolve(strict=True)
        output = Path(os.environ.get('XONE_KAFKA_LOSS_ARTIFACTS',
                                     str(ROOT / 'integration/artifacts/local/parser-round46/go-kafka-retention-cold')))
        output.mkdir(mode=0o700, parents=True)
        report = dict(scope='LOCAL_CONTROLLED_GO_OWNER_KAFKA_RETENTION', verdict='INCONCLUSIVE',
                      parser_binary=file_identity(binary), auditor_binary=file_identity(auditor))
        try:
            with (Infrastructure(topics=(TOPIC,)) as infra, tempfile.TemporaryDirectory(prefix='xone-kafka-loss-') as temp,
                  ExitStack() as providers):
                self.exercise_go(binary, auditor, infra, Path(temp), providers, output, report)
            self.assertEqual(file_identity(binary), report['parser_binary'])
            self.assertEqual(file_identity(auditor), report['auditor_binary'])
            report['verdict'] = 'PASS'
        finally:
            takeover.atomic_json(output / 'summary.json', report)

    def checkpoint(self, auditor, private, output, label, owner, reference, topic_id=None):
        config = takeover.checkpoint_config(owner)
        if topic_id is not None:
            config['kafka']['expected_topic_id'] = topic_id
        config_path, reference_path = private / f'{label}-audit-config.json', private / f'{label}-reference.json'
        takeover.atomic_json(config_path, config)
        takeover.atomic_json(reference_path, reference)
        path = output / f'{label}-writer-checkpoint.json'
        observer = takeover.ParserFieldTakeoverProcessTests()
        row = observer.read_writer_observation(auditor, 'checkpoint', path, '--config', str(config_path),
                                               '--reference', str(reference_path), '--require-tail-tip')['report']
        self.assertEqual((row['version'], row['reference'], row['partition']), (2, reference, 0))
        self.assertEqual(row['holder_sha256'], takeover.sha256(owner['control']['instance_id'].encode()))
        self.assertEqual(row['topic_sha256'], takeover.sha256(TOPIC.encode()))
        return row

    def observe_cold_guard(self, binary, config, directory, output, dsn):
        self.assertFalse(Path(config['state']['path']).exists())
        url, token = origin(config), config['api']['auth_token']
        samples = []
        observed = []
        log = directory / 'process.log'
        try:
            with running(str(binary), directory, config) as process:
                deadline = time.monotonic() + 20
                while time.monotonic() < deadline:
                    current = owner_routes(url, token)
                    if len(samples) < 24 or current != samples[-1]:
                        samples.append(current)
                        samples = samples[-24:]
                    self.assertIsNot(current['status']['ready'], True, 'cold owner published cleared state')
                    self.assertNotEqual(current['baseline']['http_status'], 200, 'cold owner exposed an online baseline')
                    self.assertNotEqual(current['bootstrap']['http_status'], 200, 'cold owner exposed a bootstrap')
                    observed = recent_status_errors(log, CHAIN)
                    if any(row['error_code'] == GUARD for row in observed):
                        if (current['status']['ready'] is False and current['status']['http_status'] in (200, 503)
                                and current['baseline']['http_status'] == current['bootstrap']['http_status'] == 503):
                            return dict(guard=GUARD, outcome='NOT_READY', observations=samples)
                        if process.poll() is not None and all(row['http_status'] is None for row in current.values()):
                            return dict(guard=GUARD, outcome='EXITED_WITHOUT_READY', observations=samples)
                    time.sleep(0.15)
                self.fail(f'cold owner did not demonstrate the missing-commit-floor guard: {observed}')
        finally:
            takeover.atomic_json(output / 'cold-reads.json', {'observations': samples, 'errors': observed})
            if log.is_file():
                keep_log(log, output / 'cold-process.log', token, dsn)

    def exercise_go(self, binary, auditor, infra, root, providers, output, report):
        chain = Chain()
        source = providers.enter_context(fixture_endpoint(chain.provider(False)))
        witness = providers.enter_context(fixture_endpoint(chain.provider(True)))
        old_dir = root / 'original'
        original = takeover.go_owner_config(old_dir, infra, source, 'r46-committed-owner')
        original['chains'][0]['rpc_urls'] = [source, witness]
        with ExitStack() as original_owner:
            old = takeover.start_owner(original_owner, binary, old_dir, original, ready=True)
            old_ref = old['status_before']['snapshot_ref']
            self.assertEqual(old_ref['block'], takeover.go_reference(chain))
            old_checkpoint = self.checkpoint(auditor, root, output, 'old', old, old_ref)
        floor = expired_lease(infra)
        self.assertEqual(floor['holder'], original['control']['instance_id'])
        self.assertGreaterEqual(floor['journal_seq'], old_ref['journal_seq'])
        self.assertTrue(all(floor[key] > 0 for key in COUNTERS))
        report['post_stop_lease'] = floor
        before = watermark(infra)
        self.assertEqual(before['topic_id'], old_checkpoint['topic_id'])
        self.assertGreaterEqual(before['latest'], old_checkpoint['next_offset'])
        report['before_retention'] = before
        expire_owner_cursor(infra, root, old_checkpoint['begin_offset'], topic=TOPIC)
        retained = watermark(infra)
        self.assertEqual(retained, dict(topic_id=before['topic_id'], earliest=before['latest'], latest=before['latest']))
        report['after_retention'] = retained

        chain.head += 2
        report['healthy_finalized_head'] = takeover.go_reference(chain)
        cold_dir = root / 'cold'
        cold = takeover.go_owner_config(cold_dir, infra, source, COLD_ID)
        cold['chains'][0]['rpc_urls'] = [source, witness]
        dsn = infra.dsnfile.read_bytes().strip()
        report['cold'] = self.observe_cold_guard(binary, cold, cold_dir, output, dsn)
        cold_floor = expired_lease(infra)
        self.assertGreater(cold_floor['cold_acquires'], floor['cold_acquires'])
        self.assertEqual(tuple(cold_floor[key] for key in COUNTERS), tuple(floor[key] for key in COUNTERS))
        self.assertEqual(watermark(infra), retained, 'cold owner appended to the trimmed same-ID partition')
        report['after_cold_lease'] = cold_floor
        report['after_cold_watermark'] = retained

        # Keep the broker truncated. Only the local KV directory changes between the two starts.
        warm_dir = root / 'warm'
        warm = takeover.go_owner_config(warm_dir, infra, source, 'r46-warm-owner')
        warm['chains'][0]['rpc_urls'] = [source, witness]
        warm['state']['path'] = original['state']['path']
        lock = Path(original['state']['path']) / CHAIN.replace(':', '-') / 'LOCK'
        previous_inode = lock.stat().st_ino
        try:
            with ExitStack() as warm_owner:
                active = takeover.start_owner(warm_owner, binary, warm_dir, warm, ready=True)
                recovered = active['status_before']['snapshot_ref']
                self.assertEqual(recovered['block'], report['healthy_finalized_head'])
                self.assertEqual(recovered['journal_seq'], floor['journal_seq'] + 1)
                self.assertEqual(lock.stat().st_ino, previous_inode)
                routes = owner_routes(active['url'], active['token'])
                self.assertEqual((routes['baseline']['http_status'], routes['baseline']['reference']), (200, recovered))
                self.assertEqual(routes['bootstrap']['http_status'], 200)
                point = self.checkpoint(auditor, root, output, 'warm', active, recovered, topic_id=retained['topic_id'])
                self.assertGreaterEqual(point['begin_offset'], retained['latest'])
                self.assertGreater(point['next_offset'], point['begin_offset'])
                report['warm'] = dict(reference=recovered, original_lock_inode=previous_inode, routes=routes,
                                      watermark=watermark(infra))
                self.assertEqual(report['warm']['watermark']['topic_id'], retained['topic_id'])
        finally:
            log = warm_dir / 'process.log'
            if log.is_file():
                keep_log(log, output / 'warm-process.log', warm['api']['auth_token'], dsn)


if __name__ == '__main__':
    unittest.main()

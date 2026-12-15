"""Exercise Go owner recovery after Kafka retention and same-name Kafka replacement."""

import base64
from contextlib import ExitStack
import gzip
import json
import os
from pathlib import Path
import re
import secrets
import sys
import tempfile
import time
import unittest


TESTS = Path(__file__).resolve().parent
TOOLS = TESTS.parent
sys.path[:0] = [str(TOOLS), str(TESTS)]
from configuration import ROOT, config_for
import current_v2_evidence as v2
from infrastructure import Infrastructure, KAFKA, KAFKA_TOOL_HEAP, PG, command, port
from parser_build_manifest import file_identity
from parser_tls_process import origin
from r01_r04_recovery_process import expire_owner_cursor, topic_offset
from r01_public_catalog_solana_process import read_http
from r04_solana_head_first_recovery import running
from r01_public_catalog_solana_rebuild import canonical_json_digest
from reorg_smoke import Chain, RouterConsumptionEvidence
import test_parser_field_takeover_process as takeover
from test_parser_field_process import fixture_endpoint
from test_parser_standby_process import recent_status_errors


CHAIN, TOPIC = takeover.CHAIN, takeover.TOPIC
COLD_ID = 'r46-empty-local-owner'
GUARD = 'JOURNAL_COMMITTED_FLOOR_MISSING'
REPLACED_GUARD = 'JOURNAL_TOPIC_ID_CHANGED'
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


def replace_topic(infra):
    topics = ['kafka-topics.sh', '--bootstrap-server', infra.broker]
    infra.kafka_command([*topics, '--delete', '--topic', TOPIC])
    deadline = time.monotonic() + 15
    while TOPIC in infra.kafka_command([*topics, '--list']).splitlines():
        if time.monotonic() >= deadline:
            raise RuntimeError('disposable original topic did not disappear')
        time.sleep(0.2)
    infra.kafka_command([*topics, '--create', '--topic', TOPIC, '--partitions', '1', '--replication-factor', '1'])


def seed_replacement(infra, count):
    if not 0 < count <= 256:
        raise RuntimeError('unexpected tiny fixture topic high watermark')
    # Use plain synchronous writes to generate exactly count physical offsets. The replacement
    # records will all be clipped while every Parser is stopped.
    payload = ''.join(f'disposable-replacement-offset-{i}\n' for i in range(count))
    args = ['--topic', TOPIC, '--sync', '--producer-property', 'enable.idempotence=false',
            '--producer-property', 'acks=all', '--producer-property', 'max.block.ms=5000',
            '--producer-property', 'request.timeout.ms=3000', '--producer-property', 'delivery.timeout.ms=5000']
    producer = 'kafka-console-producer.sh'
    if infra.kafka_container:
        infra.docker(['exec', '-i', '-e', f'KAFKA_HEAP_OPTS={KAFKA_TOOL_HEAP}', infra.kafka_container,
                      '/opt/kafka/bin/' + producer, '--bootstrap-server', 'localhost:9092', *args],
                     input=payload, timeout=15)
    else:
        command([KAFKA / 'bin' / producer, '--bootstrap-server', infra.broker, *args], input=payload, timeout=15,
                env=dict(infra.env, KAFKA_HEAP_OPTS=KAFKA_TOOL_HEAP))


def pg_query(infra, sql):
    flags = ['-XAt', '-U', 'xone_test', '-d', 'postgres', '-v', 'ON_ERROR_STOP=1',
             '-v', f'chain={CHAIN}', '-v', f'cold_holder={COLD_ID}']
    if infra.pg_container:
        return infra.docker(['exec', '-i', infra.pg_container, 'psql', *flags], input=sql, timeout=8)
    return command([PG / 'psql', '-h', '127.0.0.1', '-p', infra.pgport, *flags], input=sql, timeout=8)


def journal_binding(infra):
    sql = """SELECT json_build_object('topic_name', b.topic_name, 'topic_id', replace(b.topic_id::text, '-', ''),
      'audit_bindings', (SELECT count(*) FROM xone.control_audit WHERE chain_key = b.chain_key
        AND event = 'JOURNAL_TOPIC_BOUND'))
      FROM xone.chain_journal_binding b WHERE b.chain_key = :'chain';"""
    result = pg_query(infra, sql).strip()
    return json.loads(result) if result else None


def lease_projection(infra):
    sql = """SELECT json_build_object('holder', l.holder, 'writer_epoch', l.writer_epoch,
      'expired', l.expires_at <= clock_timestamp(), 'online_generation', l.online_generation,
      'canonical_epoch', l.canonical_epoch, 'journal_seq', l.journal_seq,
      'cold_acquires', (SELECT count(*) FROM xone.control_audit WHERE chain_key = l.chain_key
        AND holder = :'cold_holder' AND event = 'LEASE_ACQUIRED'))
      FROM xone.chain_lease l WHERE l.chain_key = :'chain';"""
    return json.loads(pg_query(infra, sql))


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


class ArchivedPairChain(Chain):
    """Only pair identity is from Ethereum. Blocks, receipts and reserves remain local."""
    pool_address = v2.POOL['id']
    bundle_sha = '818cda73d42cb9be55303d90f789a19d6dee36b29865ffb0f98c0bfe83d0bf5c'
    block_hash = '0xf70886a3ca08bbf7297b0df0e0b8418420bd6ee39fb0db9b81b52cd638bbd1c9'

    def __init__(self, root):
        super().__init__()
        path = (ROOT / 'integration/test/source/deployment-catalog/evidence'
                / 'ethereum-historical-current-v2/current-v2-public/responses.json.gz')
        bundle = path.read_bytes()
        v2.require(v2.sha(bundle) == self.bundle_sha, 'PAIR_ARCHIVE_CHANGED')
        wanted = {'eth_getCode': None, '0xc45a0155': v2.POOL['v2']['expected_factory'],
                  '0x0dfe1681': v2.POOL['token0'], '0xd21220a7': v2.POOL['token1']}
        anchor = dict(blockHash=self.block_hash, requireCanonical=True)
        self.pair_identity = {}
        for row in json.loads(gzip.decompress(bundle))['records']:
            raw = base64.b64decode(row['data'], validate=True)
            entry = json.loads(base64.b64decode(json.loads(raw)['Payload']['Data'], validate=True))
            method, params = entry.get('method'), entry.get('params')
            if method not in ('eth_getCode', 'eth_call') or params[1] != anchor:
                continue
            key = method if method == 'eth_getCode' else params[0]['data']
            target = params[0] if method == 'eth_getCode' else params[0]['to']
            if target != self.pool_address or key not in wanted:
                continue
            record = root / row['name']
            record.write_bytes(raw)
            value = json.loads(v2.sealed_record(record)[3])['result']
            if key == 'eth_getCode':
                v2.require(v2.sha(bytes.fromhex(value[2:])) == v2.POOL['v2']['expected_code_sha256'],
                           'PAIR_RUNTIME_CHANGED')
            else:
                v2.require(value == '0x' + wanted[key][2:].zfill(64), 'PAIR_ADDRESS_CHANGED')
            self.pair_identity[key] = value
        v2.require(self.pair_identity.keys() == wanted.keys(), 'PAIR_IDENTITY_INCOMPLETE')


def cold_requests(pool):
    # ExactIn crosses an integer rounding boundary between fixture blocks 280 and 281
    # in both directions. A stale pool cannot pass by returning the new reference alone.
    for sell, buy in ((pool['token0'], pool['token1']), (pool['token1'], pool['token0'])):
        pair = dict(chainKey=CHAIN, sellToken=sell, buyToken=buy, slippageBps=50,
                    verification='FAST', constraints=dict(maxHops=1))
        yield '/v1/quote', dict(pair, kind='EXACT_IN', sellAmount='201085')
        yield '/v1/quote-exact-out', dict(pair, kind='EXACT_OUT', buyAmount='200015', maxSellAmount='500000')


def cold_amounts(request, reserves, forward):
    x, y = reserves if forward else reserves[::-1]
    if request['kind'] == 'EXACT_IN':
        sold = int(request['sellAmount'])
        bought = sold * 997 * y // (1000 * x + sold * 997)
    else:
        bought = int(request['buyAmount'])
        denominator = 997 * (y - bought)
        sold = (1000 * x * bought + denominator - 1) // denominator
    return str(sold), str(bought)


class ParserKafkaLossProcessTests(unittest.TestCase):
    @unittest.skipUnless(os.environ.get('XONE_PARSER_KAFKA_COLD_TEST') == '1', 'opt in to isolated Kafka cold recovery')
    def test_go_empty_owner_recovers_from_projected_floor_and_continues_after_full_retention(self):
        self.exercise_scenario(self.exercise_cold, 'COLD', 'go-kafka-projected-cold',
                               'LOCAL_CONTROLLED_GO_OWNER_PROJECTED_COLD_RECOVERY')

    @unittest.skipUnless(os.environ.get('XONE_PARSER_KAFKA_LOSS_TEST') == '1', 'opt in to isolated Kafka retention')
    def test_go_legacy_cold_owner_fails_closed_but_same_kv_recovers_after_full_retention(self):
        self.exercise_scenario(self.exercise_go, 'LOSS', 'parser-round46/go-kafka-retention-cold',
                               'LOCAL_CONTROLLED_GO_OWNER_KAFKA_RETENTION')

    @unittest.skipUnless(os.environ.get('XONE_PARSER_KAFKA_REPLACEMENT_TEST') == '1', 'opt in to isolated Kafka replacement')
    def test_go_warm_owner_rejects_same_name_replacement_after_full_retention(self):
        self.exercise_scenario(self.exercise_replacement, 'REPLACEMENT', 'parser-round47/go-kafka-replacement',
                               'LOCAL_CONTROLLED_GO_OWNER_KAFKA_TOPIC_REPLACEMENT')

    def exercise_scenario(self, exercise, kind, default_output, scope):
        binary = Path(os.environ[f'XONE_KAFKA_{kind}_GO_PARSER']).resolve(strict=True)
        auditor = Path(os.environ[f'XONE_KAFKA_{kind}_SOURCE_EVIDENCE']).resolve(strict=True)
        output = Path(os.environ.get(f'XONE_KAFKA_{kind}_ARTIFACTS', str(ROOT / 'integration/artifacts/local' / default_output)))
        output.mkdir(mode=0o700, parents=True)
        report = dict(scope=scope, verdict='INCONCLUSIVE',
                      parser_binary=file_identity(binary), auditor_binary=file_identity(auditor))
        try:
            with (Infrastructure(topics=(TOPIC,)) as infra, tempfile.TemporaryDirectory(prefix='xone-kafka-loss-') as temp,
                  ExitStack() as providers):
                exercise(binary, auditor, infra, Path(temp), providers, output, report)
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
        unit = output / f'{label}-writer-unit.pb'
        row = observer.read_writer_observation(auditor, 'checkpoint', path, '--config', str(config_path),
                                               '--reference', str(reference_path), '--require-tail-tip',
                                               '--unit-out', str(unit))['report']
        self.assertEqual((row['version'], row['reference'], row['partition']), (3, reference, 0))
        self.assertEqual(row['scope'], 'PARSER_COMMITTED_CHECKPOINT')
        self.assertEqual(row['commit_payload_sha256'], takeover.sha256(unit.read_bytes()))
        if topic_id is not None:
            self.assertEqual(row['topic_id'], topic_id)
        self.assertEqual(row['holder_sha256'], takeover.sha256(owner['control']['instance_id'].encode()))
        self.assertEqual(row['topic_sha256'], takeover.sha256(TOPIC.encode()))
        return row

    def observe_cold_guard(self, binary, config, directory, output, dsn):
        self.assertFalse(Path(config['state']['path']).exists())
        return self.observe_startup_rejection(binary, config, directory, output, dsn, 'cold', GUARD)

    def observe_startup_rejection(self, binary, config, directory, output, dsn, label, guard):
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
                    self.assertIsNot(current['status']['ready'], True, 'rejected owner published ready state')
                    self.assertNotEqual(current['baseline']['http_status'], 200, 'rejected owner exposed an online baseline')
                    self.assertNotEqual(current['bootstrap']['http_status'], 200, 'rejected owner exposed a bootstrap')
                    observed = recent_status_errors(log, CHAIN)
                    if any(row['error_code'] == guard for row in observed):
                        if (current['status']['ready'] is False and current['status']['http_status'] in (200, 503)
                                and current['baseline']['http_status'] == current['bootstrap']['http_status'] == 503):
                            return dict(guard=guard, outcome='NOT_READY', observations=samples)
                        if process.poll() is not None and all(row['http_status'] is None for row in current.values()):
                            return dict(guard=guard, outcome='EXITED_WITHOUT_READY', observations=samples)
                    time.sleep(0.15)
                self.fail(f'{label} owner did not demonstrate {guard}: {observed}')
        finally:
            takeover.atomic_json(output / f'{label}-reads.json', {'observations': samples, 'errors': observed})
            if log.is_file():
                keep_log(log, output / f'{label}-process.log', token, dsn)

    def exercise_replacement(self, binary, auditor, infra, root, providers, output, report):
        self.assertIsNone(journal_binding(infra), 'disposable PostgreSQL unexpectedly already has a binding')
        chain = Chain()
        source = providers.enter_context(fixture_endpoint(chain.provider(False)))
        witness = providers.enter_context(fixture_endpoint(chain.provider(True)))
        original_dir = root / 'original'
        original = takeover.go_owner_config(original_dir, infra, source, 'r47-original-owner')
        original['chains'][0]['rpc_urls'] = [source, witness]
        original_id = topic_identity(infra)
        expected_binding = dict(topic_name=TOPIC, topic_id=original_id, audit_bindings=1)
        with ExitStack() as owner:
            active = takeover.start_owner(owner, binary, original_dir, original, ready=True)
            reference = active['status_before']['snapshot_ref']
            self.assertEqual(reference['block'], takeover.go_reference(chain))
            original_point = self.checkpoint(auditor, root, output, 'original', active, reference, topic_id=original_id)
            report['first_binding'] = journal_binding(infra)
            self.assertEqual(report['first_binding'], expected_binding)
        original_kv = Path(original['state']['path']) / CHAIN.replace(':', '-')
        lock = original_kv / 'LOCK'
        lock_identity = (lock.stat().st_dev, lock.stat().st_ino)
        report['original_lock'] = dict(device=lock_identity[0], inode=lock_identity[1])
        floor = report['original_pg_floor'] = expired_lease(infra)
        self.assertTrue(all(floor[key] > 0 for key in COUNTERS))
        self.assertGreaterEqual(floor['journal_seq'], reference['journal_seq'])
        before = report['original_watermark'] = watermark(infra)
        self.assertEqual(before['topic_id'], original_id)
        self.assertEqual(before['earliest'], 0)
        self.assertGreaterEqual(before['latest'], original_point['next_offset'])

        replace_topic(infra)
        fresh = report['replacement_created'] = watermark(infra)
        replacement_id = fresh['topic_id']
        self.assertNotEqual(replacement_id, original_id)
        self.assertEqual((fresh['earliest'], fresh['latest']), (0, 0))
        seed_replacement(infra, before['latest'])
        seeded = report['replacement_seeded'] = watermark(infra)
        self.assertEqual(seeded, dict(topic_id=replacement_id, earliest=0, latest=before['latest']))
        expire_owner_cursor(infra, root, 0, topic=TOPIC)
        clipped = report['replacement_after_clipping'] = watermark(infra)
        self.assertEqual(clipped, dict(topic_id=replacement_id, earliest=before['latest'], latest=before['latest']))

        chain.head += 2
        report['healthy_finalized_head'] = takeover.go_reference(chain)
        restarted_dir = root / 'restart'
        restarted = takeover.go_owner_config(restarted_dir, infra, source, 'r47-restart-owner')
        restarted['chains'][0]['rpc_urls'] = [source, witness]
        restarted['state']['path'] = original['state']['path']
        report['replacement_restart'] = self.observe_startup_rejection(
            binary, restarted, restarted_dir, output, infra.dsnfile.read_bytes().strip(), 'restart', REPLACED_GUARD)
        self.assertEqual((lock.stat().st_dev, lock.stat().st_ino), lock_identity)
        after = report['restart_pg_floor'] = expired_lease(infra)
        report['restart_pg_binding'] = journal_binding(infra)
        report['restart_kafka_watermark'] = watermark(infra)
        self.assertEqual(tuple(after[key] for key in COUNTERS), tuple(floor[key] for key in COUNTERS))
        self.assertEqual(report['restart_pg_binding'], expected_binding)
        self.assertEqual(report['restart_kafka_watermark'], clipped, 'restarted owner appended to replacement topic')

    def trim_original(self, binary, auditor, infra, root, providers, output, report):
        chain = ArchivedPairChain(root) if 'pair_identity' in report else Chain()
        source = providers.enter_context(fixture_endpoint(chain.provider(False)))
        witness = providers.enter_context(fixture_endpoint(chain.provider(True)))
        old_dir = root / 'original'
        original = takeover.go_owner_config(old_dir, infra, source, 'r46-committed-owner')
        if chain.pair_identity is not None:
            original['chains'][0]['pools'][0].update(v2.POOL, protocol='uniswap-v2')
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
        return chain, source, witness, original

    def cold_router(self, stack, root, infra, owner, binary, evidence):
        directory = root / 'cold-router'
        listen = port()
        self.assertNotEqual(str(listen), owner['api']['listen'].split(':')[-1])
        config = config_for('dex-router', directory, secrets.token_urlsafe(32), listen)
        config['chains'] = [dict(owner['chains'][0], pools=[], rpc_urls=[])]
        config['journal'].update(transport='kafka', source_urls=[origin(owner)], poll_interval_ms=100,
                                 request_timeout_ms=10000, source_auth_tokens={origin(owner): owner['api']['auth_token']})
        config['journal']['kafka'].update(brokers=[infra.broker], topics={CHAIN: TOPIC},
                                           replica_id='cold-router', transaction_timeout_ms=4000)
        config['routing'].update(max_state_age_ms=120000, quote_ttl_ms=60000, route_activation_cost='0')
        peer = RouterConsumptionEvidence(root, [listen, int(owner['api']['listen'].split(':')[-1])])
        peer.configure('router', config)
        self.assertFalse(Path(config['state']['path']).exists())
        process = stack.enter_context(running(str(binary), directory, config))

        def request(path, body=None):
            return read_http(origin(config) + path, config['api']['auth_token'], body)

        takeover.await_http(process, lambda: request('/health/live'), lambda r: r['http_status'] == 200,
                            time.monotonic() + 25, 'cold-router-live')
        evidence['before_owner'] = before = dict(health=request('/health/ready'), quotes=[])
        self.assertEqual(before['health']['http_status'], 503)
        peer.unavailable('router', 'before_owner')
        pool, = owner['chains'][0]['pools']
        for path, body in cold_requests(pool):
            response = request(path, body)
            before['quotes'].append(dict(request=body, response=response))
            self.assertEqual(response['http_status'], 503)
            self.assertEqual(response['body']['error'], 'CHAIN_NOT_READY')
            self.assertTrue({'quoteId', 'snapshotRef', 'routes'}.isdisjoint(response['body']))
        return peer, request, pool

    def router_quotes(self, router, label, ref, witness, gaps, evidence, start):
        peer, request, pool = router

        def public(_, path):
            response = request(path)
            return response['http_status'], response.get('body')

        peer.ready('router', label, ref, public)
        head = peer.latest['router']
        evidence[label] = result = dict(replica_observed_ns=time.monotonic_ns() - start, quotes=[],
                                        exact_out_rejections=[])
        self.assertEqual(head['history_gaps'], gaps)
        self.assertEqual(head['scope_pool_count'], 1)
        self.assertEqual(head['quote_view_id'], canonical_json_digest(ref))
        self.assertEqual(request('/health/ready')['http_status'], 200)
        for path, body in cold_requests(pool):
            response = request(path, body)
            row = dict(request=body, response=response, elapsed_ns=time.monotonic_ns() - start)
            if body['kind'] == 'EXACT_OUT' and 'v2' not in pool:
                # The local evm:31337 reserve-only pair has no admitted ExactOut
                # deployment. Do not count a refusal as an amount comparison.
                result['exact_out_rejections'].append(row)
                self.assertEqual(response['http_status'], 404)
                self.assertEqual(response['body'], {'error': 'NO_ROUTE'})
                continue
            result['quotes'].append(row)
            self.assertEqual(response['http_status'], 200, response.get('body'))
        # Read reserves independently of the Router and Parser at the exact committed hash.
        params = [dict(to=pool['id'], data='0x0902f1ac'), dict(blockHash=ref['block']['hash'], requireCanonical=True)]
        rpc = dict(jsonrpc='2.0', id=1, method='eth_call', params=params)
        result['reserves'] = read_http(witness, '', rpc)
        result['rpc_request'] = rpc
        self.assertEqual(result['reserves']['http_status'], 200)
        raw = result['reserves']['body']['result']
        self.assertRegex(raw, r'^0x[0-9a-f]{192}$')
        reserves = (int(raw[2:66], 16), int(raw[66:130], 16))
        for row in result['quotes']:
            body, q = row['request'], row['response']['body']
            self.assertTrue(q['estimateOnly'])
            self.assertNotIn('quoteId', q)
            for key in ('chainKey', 'kind', 'sellToken', 'buyToken'):
                self.assertEqual(q[key], body[key])
            self.assertEqual(q['snapshotRef'], ref)
            self.assertEqual(q['quoteViewId'], head['quote_view_id'])
            self.assertEqual(q['graphVersion'], head['graph_version'])
            route, = q['routes']
            out = body['kind'] == 'EXACT_OUT'
            forward = body['sellToken'] == pool['token0']
            path = route if out else route['path']
            self.assertEqual(path['tokens'], [body['sellToken'], body['buyToken']])
            self.assertEqual(path['edges'], [dict(pool_id=pool['id'], protocol='uniswap-v2',
                                                   zero_for_one=forward, to=body['buyToken'])])
            sold, bought = cold_amounts(body, reserves, forward)
            self.assertEqual(q['requiredSellAmount' if out else 'consumedIn'], sold)
            if out:
                self.assertEqual(route['factory'], pool['v2']['expected_factory'])
            self.assertEqual(q['grossBuyAmount'], bought)
            self.assertEqual((route['amount_in'], route['amount_out']), (sold, bought))

    def exercise_cold(self, binary, auditor, infra, root, providers, output, report):
        if os.environ.get('XONE_KAFKA_COLD_PAIR_IDENTITY') == '1':
            self.assertIn('XONE_KAFKA_COLD_ROUTER', os.environ)
            report['pair_identity'] = dict(bundle_sha256=ArchivedPairChain.bundle_sha,
                                           identity_block_hash=ArchivedPairChain.block_hash,
                                           pair=ArchivedPairChain.pool_address, synthetic_reserves=True)
        chain, source, witness, _ = self.trim_original(binary, auditor, infra, root, providers, output, report)
        retained, lease = report['after_retention'], report['post_stop_lease']

        def projection():
            raw = pg_query(infra, "SELECT journal_recovery_floor FROM xone.chain_lease WHERE chain_key=:'chain';")
            floor = json.loads(raw)
            self.assertEqual(floor['topic_id'], retained['topic_id'])
            return floor

        prior = report['expired_projection'] = projection()
        old = prior['reference']
        self.assertEqual(old['block'], takeover.go_reference(chain))
        for key in (*COUNTERS, 'writer_epoch'):
            self.assertEqual(old[key], lease[key])
        self.assertEqual(prior['next_offset'] + 1, retained['latest'])
        gaps = [{'from': 1, 'to': chain.head - 1, 'reason': 'HEAD_FIRST_HISTORY_DECOUPLED'}]
        self.assertEqual(prior['history_gaps'], gaps)
        chain.head += 180
        gaps.append({'from': old['block']['number_or_slot'] + 1, 'to': chain.head - 1,
                     'reason': 'HEAD_FIRST_HISTORY_DECOUPLED'})
        directory = root / 'cold'
        config = takeover.go_owner_config(directory, infra, source, COLD_ID)
        if chain.pair_identity is not None:
            config['chains'][0]['pools'][0].update(v2.POOL, protocol='uniswap-v2')
        config['chains'][0]['rpc_urls'] = [source, witness]
        self.assertFalse(Path(config['state']['path']).exists())
        with ExitStack() as stack:
            router = None
            if 'XONE_KAFKA_COLD_ROUTER' in os.environ:
                router_bin = Path(os.environ['XONE_KAFKA_COLD_ROUTER']).resolve(strict=True)
                report['router'] = evidence = dict(binary=file_identity(router_bin))
                router = self.cold_router(stack, root, infra, config, router_bin, evidence)
                self.assertEqual(projection(), prior)
                self.assertEqual(watermark(infra), retained)
            start = time.monotonic_ns()
            owner = takeover.start_owner(stack, binary, directory, config, ready=True)
            status = owner['status_before']
            begin = retained['latest']
            for step, (label, kind) in enumerate((('recovered', 'ONLINE_BASELINE_COMMIT'), ('continued', 'BLOCK_COMMIT'))):
                if step:
                    start = time.monotonic_ns()
                    chain.head += 1
                    target = takeover.go_reference(chain)
                    status = takeover.await_http(
                        owner['process'], lambda: takeover.owner_read(owner, owner['status_path']),
                        lambda reply: takeover.owner_ready(owner, reply)
                        and reply['body']['snapshot_ref']['block'] == target,
                        time.monotonic() + 25, label)
                ref = status['snapshot_ref']
                self.assertEqual(ref['block'], takeover.go_reference(chain))
                self.assertEqual(ref['journal_seq'], old['journal_seq'] + 1 + step)
                self.assertEqual(ref['online_generation'], old['online_generation'] + 1)
                self.assertEqual(ref['canonical_epoch'], old['canonical_epoch'])
                self.assertGreater(ref['writer_epoch'], old['writer_epoch'])
                self.assertEqual(ref['writer_epoch'], owner['status_before']['snapshot_ref']['writer_epoch'])
                self.assertEqual(status['history_gaps'], gaps)
                if router:
                    observed = time.monotonic_ns() - start
                    self.router_quotes(router, label, ref, witness, gaps, evidence, start)
                    evidence[label]['owner_observed_ns'] = observed
                point = self.checkpoint(auditor, root, output, label, owner, ref, topic_id=retained['topic_id'])
                if router:
                    self.assertEqual(router[0].latest['router']['topic_id'], point['topic_id'])
                    self.assertEqual(router[0].latest['router']['cursor']['offset'], point['next_offset'])
                self.assertEqual((point['unit_kind'], point['begin_offset']), (kind, begin))
                self.assertGreater(point['next_offset'], begin)
                current = report[label] = projection()
                self.assertEqual(current['reference'], ref)
                self.assertEqual(current['kind'], kind)
                self.assertEqual(current['next_offset'], point['next_offset'])
                self.assertEqual(current['history_gaps'], gaps)
                begin = point['next_offset'] + 1
            report['after_continue'] = watermark(infra)
            self.assertEqual(report['after_continue'], dict(retained, latest=begin))
            if router:
                evidence['replica'] = router[0].report()
                self.assertEqual(evidence['binary'], file_identity(router_bin))

    def exercise_go(self, binary, auditor, infra, root, providers, output, report):
        chain, source, witness, original = self.trim_original(binary, auditor, infra, root, providers, output, report)
        retained, floor = report['after_retention'], report['post_stop_lease']

        # Model an upgraded legacy deployment with a committed sequence but no
        # exact projection from a writer that supports cold recovery.
        pg_query(infra, "UPDATE xone.chain_lease SET journal_recovery_floor=NULL WHERE chain_key=:'chain';")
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

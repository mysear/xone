#!/usr/bin/env python3
"""Exercise complete Kafka retention and cold local Agave owner/Router recovery."""
import argparse
import base64
from copy import deepcopy
import json
from pathlib import Path
import re
import secrets
import shutil
import tempfile
import time

from bank_grid_oracle import Oracle
from configuration import config_for
from infrastructure import Infrastructure, PG, command, port
from live_bank_quote_parity import CHAIN, pools_by_protocol, request_cases, requests, stage
from native_cold_kafka import audit, audit_first
from native_cold_validator import validator
from parser_build_manifest import file_identity
from parser_field_sampler import atomic_json
from parser_tls_process import origin
from r01_public_catalog_solana_bank import (
    audit_native_archive_pair, captured_owner_bank, capture_receipts,
    receipt_contains_bank, rpc_read, verify_native_report,
)
from r01_public_catalog_solana_process import read_http
from r01_public_catalog_solana_rebuild import canonical_json_digest, require
from r01_r04_recovery_process import expire_owner_cursor, topic_offset
from r04_solana_head_first_recovery import await_http, running
from reorg_smoke import RouterConsumptionEvidence


TOPIC = 'canonical.solana-localnet.v1'
PREFIX = '/internal/chains/' + CHAIN


class Peer(RouterConsumptionEvidence):
    chain = CHAIN
    topic = TOPIC
    route = PREFIX + '/replica-evidence'


def projection(infra):
    sql = """SELECT json_build_object('holder', holder, 'expired', expires_at <= clock_timestamp(),
              'journal_seq', journal_seq, 'floor', journal_recovery_floor)
              FROM xone.chain_lease WHERE chain_key='solana:localnet';"""
    flags = ['-XAt', '-U', 'xone_test', '-d', 'postgres', '-v', 'ON_ERROR_STOP=1']
    if infra.pg_container:
        raw = infra.docker(['exec', '-i', infra.pg_container, 'psql', *flags], input=sql, timeout=8)
    else:
        raw = command([PG / 'psql', '-h', '127.0.0.1', '-p', infra.pgport, *flags], input=sql, timeout=8)
    row = json.loads(raw)
    require(row['journal_seq'] == row['floor']['reference']['journal_seq'], 'incomplete PostgreSQL floor')
    return row


def watermark(infra):
    response = infra.kafka_command(['kafka-topics.sh', '--bootstrap-server', infra.broker,
                                    '--describe', '--topic', TOPIC])
    identity, = re.findall(r'\bTopicId:\s+([A-Za-z0-9_-]{22})(?=\s|$)', response)
    topic = base64.b64decode(identity + '==', altchars=b'-_', validate=True).hex()
    return dict(topic_id=topic, earliest=topic_offset(infra, 'earliest', topic=TOPIC),
                latest=topic_offset(infra, 'latest', topic=TOPIC))


def clip(infra, root, old):
    deadline = time.monotonic() + 40
    while not (expired := projection(infra))['expired']:
        require(time.monotonic() < deadline, 'original lease not expired')
        time.sleep(.25)
    floor = expired['floor']
    before = watermark(infra)
    require(floor['topic_id'] == before['topic_id'] and before['earliest'] == 0
            and before['latest'] == floor['next_offset'] + 1
            and floor['reference']['journal_seq'] >= old['reference']['journal_seq']
            and floor['reference']['writer_epoch'] == old['reference']['writer_epoch'],
            'old committed floor mismatch')
    expire_owner_cursor(infra, root, floor['next_offset'], topic=TOPIC)
    after = watermark(infra)
    require(after == dict(before, earliest=before['latest']) and projection(infra) == expired,
            'unexpected physical trim boundary')
    return dict(before=before, after=after, expired=expired)


def configure(base, infra, state, name):
    owner = deepcopy(base)
    owner['api'].update(listen=f'127.0.0.1:{port()}', requests_per_minute=3000)
    owner['history']['enabled'] = False
    owner['control'].update(backend='postgres', dsn_file=str(infra.dsnfile), instance_id=name,
                            lease_ttl_ms=12000, renewal_ms=1000, min_commit_remaining_ms=5000)
    owner['state']['path'] = str(state)
    owner['journal'].update(transport='kafka', source_urls=[], poll_interval_ms=100, request_timeout_ms=10000)
    owner['journal']['kafka'].update(brokers=[infra.broker], replica_id=name, topics={CHAIN: TOPIC},
                                        transaction_timeout_ms=4000)
    owner['yellowstone'][CHAIN]['max_stream_slots'] = 16
    return owner


def consumer(root, owner, peer):
    config = config_for('dex-router', root, secrets.token_urlsafe(32), port())
    # Ten private probes per second plus two 16-request quote batches.
    config['api']['requests_per_minute'] = 3000
    config['chains'] = [dict(owner['chains'][0], rpc_urls=[], pools=[])]
    config['journal'] = deepcopy(owner['journal'])
    config['journal']['kafka']['replica_id'] = 'solana-cold-router'
    config['journal'].update(source_urls=[origin(owner)], source_auth_tokens={origin(owner): owner['api']['auth_token']})
    config['routing'].update(max_state_age_ms=120000, route_activation_cost='0')
    peer.configure('router', config)
    return config


def get(config, path, payload=None):
    return read_http(origin(config) + path, config['api']['auth_token'], payload)


def baseline(process, owner):
    return await_http(process, lambda: get(owner, PREFIX + '/baseline'), lambda r: r['http_status'] == 200,
                      time.monotonic() + 90, 'native-bank-baseline')


def wait_history(endpoint):
    # Ensure a nonempty prior history gap even on a slow validator boot.
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        record = rpc_read(endpoint, 'getBlocks', [1, 4, {'commitment': 'finalized'}],
                          timeout=3, allow_redirects=False)
        require(record['http_status'] == 200 and isinstance(record['response'].get('result'), list),
                'unavailable validator history')
        if 4 in record['response']['result']:
            return
        time.sleep(.25)
    raise TimeoutError('validator did not finalize original history')


def estimate(router, req):
    path = '/v1/quote' if req['kind'] == 'EXACT_IN' else '/v1/quote-exact-out'
    response = get(router, path, req)
    return dict(request=req, http_status=response['http_status'], response=response['body'])


def readiness(process, router, peer, unavailable):
    await_http(process, lambda: get(router, '/health/live'), lambda r: r['http_status'] == 200,
               time.monotonic() + 30, 'cold-router-live')
    require(get(router, '/health/ready')['http_status'] == 503, 'ready without new owner')
    peer.unavailable('router', 'owner-absent')
    rejected = [estimate(router, req) for req in unavailable]
    for row in rejected:
        body = row['response']
        require(row['http_status'] == 503 and body['error'] == 'CHAIN_NOT_READY'
                and {'quoteId', 'snapshotRef', 'routes'}.isdisjoint(body), 'quote before baseline')
    return rejected


def check_restored(old, first_record, snapshot):
    before, first, after = old['reference'], first_record['reference'], snapshot['reference']
    require(first_record['kind'] == 'ONLINE_BASELINE_COMMIT'
            and first['journal_seq'] == before['journal_seq'] + 1
            and first['journal_seq'] <= after['journal_seq']
            and first['writer_epoch'] > before['writer_epoch']
            and first['block']['number_or_slot'] <= after['block']['number_or_slot']
            and (first['journal_seq'] != after['journal_seq'] or first == after),
            'missing first recovered Bank')
    require(after['writer_epoch'] > before['writer_epoch'] and after['journal_seq'] > before['journal_seq']
            and after['online_generation'] > before['online_generation']
            and all(before[k] == after[k] for k in ('scope_hash', 'owner_assignment_version', 'adapter_set_hash')),
            'old writer or scope after cold start')
    gap = {'from': before['block']['number_or_slot'] + 1, 'to': first['block']['number_or_slot'] - 1,
           'reason': 'HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN'}
    expected = old['history_gaps'] + [gap]
    require(old['history_gaps'] and gap['from'] <= gap['to']
            and snapshot['history_gaps'][:len(expected)] == expected,
            'recovery did not retain original and offline gaps')


def check_quote(row, head, snapshot):
    require(row['http_status'] == 200 and row['response']['graphVersion'] == head['graph_version']
            and row['response']['snapshotRef'] == snapshot['reference'], 'wrong recovery quote graph')
    quality = row['response']['quality']
    require(quality['historyIndependent'] is True and quality['historyGaps'] == snapshot['history_gaps'],
            'wrong recovery quote history')


def pair_samples(process, owner, router, peer, floor, start, progress):
    await_http(process, lambda: get(owner, '/health/live'), lambda r: r['http_status'] == 200,
               time.monotonic() + 30, 'cold-parser-live')
    previous = None
    first_record = None
    # Router consumes committed Kafka units asynchronously. Keep the original
    # /baseline body because /journal alone lacks source and history_gaps.
    recent = {}
    deadline = time.monotonic() + 180
    while time.monotonic() < deadline:
        require(process.poll() is None, 'recovered owner exited')
        time.sleep(.1)
        current = get(owner, PREFIX + '/baseline')
        require(current['http_status'] in (200, 503), f"baseline response: {current['http_status']}")
        if current['http_status'] == 200:
            body = current['body']
            seq = body['reference']['journal_seq']
            require(recent.setdefault(seq, body) == body, 'conflicting recovered owner snapshots')
            if len(recent) > 64:
                del recent[min(recent)]
            progress['owner_seq'] = seq
        if recent and first_record is None:
            journal = get(owner, PREFIX + '/journal?after=' + str(floor['reference']['journal_seq']))
            require(journal['http_status'] == 200 and journal['body'], 'missing recovered owner journal')
            first_record = journal['body'][0]
            progress['first_seq'] = first_record['reference']['journal_seq']
        wire = peer.read('router')
        progress['peer_status'] = wire['http_status']
        if wire['http_status'] == 503:
            continue
        require(wire['http_status'] == 200, f"private replica response: {wire['http_status']}")
        head = wire['body']
        ref = head['reference']
        progress['router_seq'] = ref['journal_seq']
        if previous and previous['snapshot']['reference'] == ref:
            continue
        snapshot = recent.get(ref['journal_seq'])
        if snapshot is None:
            continue
        require(snapshot['reference'] == ref, 'Router diverged from recovered owner')
        pools = pools_by_protocol(snapshot)
        check_restored(floor, first_record, snapshot)
        require(head['ready'] is True and head['scope_pool_count'] == 3 and head['topic_id'] == floor['topic_id']
                and head['cursor']['topic'] == TOPIC and head['cursor']['partition'] == 0
                and head['cursor']['offset'] > floor['next_offset'] + 1
                and head['quote_view_id'] == canonical_json_digest(ref)
                and head['history_gaps'] == snapshot['history_gaps'], 'unexpected cold Router evidence')
        rows = []
        observed = time.monotonic_ns() - start
        for req, _ in request_cases(pools):
            row = estimate(router, req)
            row['elapsed_ns'] = time.monotonic_ns() - start
            if row['http_status'] in (409, 503) or row['response'].get('snapshotRef') != ref:
                require(row['http_status'] in (200, 409, 503), 'unexpected recovered quote refusal')
                break
            check_quote(row, head, snapshot)
            rows.append(row)
        progress['quotes_on_head'] = len(rows)
        if len(rows) != 16:
            continue
        sample = dict(snapshot=snapshot, replica=wire, quotes=rows, observed_ns=observed)
        if previous:
            prev = previous['snapshot']['reference']
            require(ref['journal_seq'] > prev['journal_seq'], 'regressed cold publication')
            if (ref['journal_seq'] == prev['journal_seq'] + 1
                    and ref['block']['number_or_slot'] == prev['block']['number_or_slot'] + 1
                    and ref['block']['parent_hash'] == prev['block']['hash']
                    and ref['writer_epoch'] == prev['writer_epoch']):
                return first_record, [previous, sample]
        previous = sample
    raise TimeoutError('two consecutive three-pool Bank and quote samples unavailable')



def sealed_pair(process, output, pair):
    deadline = time.monotonic() + 90
    archives = output / 'state/yellowstone/solana-localnet.archives'
    while time.monotonic() < deadline:
        require(process.poll() is None, 'owner exited before Bank archive rotation')
        receipts = capture_receipts(archives) if archives.is_dir() else []
        selected = []
        for sample in pair:
            block = sample['snapshot']['reference']['block']
            slot, blockhash = block['number_or_slot'], block['hash']
            for segment, receipt in receipts:
                if receipt_contains_bank(receipt, slot, blockhash):
                    pin = dict(segment=str(segment.relative_to(output)), archive_checksum=receipt['checksum'],
                               slot=slot, blockhash=blockhash, chain=CHAIN)
                    selected.append((pin, receipt))
                    break
        if len(selected) == 2:
            return selected
        time.sleep(.25)
    raise TimeoutError('published Banks unavailable in rotated owner archives')


def replay(args, base, selected, snapshots):
    output = args.output
    sanitized = deepcopy(base)
    sanitized['api']['auth_token'] = ''
    sanitized['state']['path'] = str(output / 'state')
    source = sanitized['yellowstone'][CHAIN]
    shutil.copyfile(source['catalog_file'], output / 'catalog.json')
    source.update(catalog_file=str(output / 'catalog.json'), manifest_directory=str(output / 'manifests'),
                  max_stream_slots=16)
    (output / 'manifests').mkdir()
    path = output / 'config-test.yaml'
    atomic_json(path, sanitized)
    pins = [pin for pin, _ in selected]
    reports = audit_native_archive_pair(args.bank_auditor, path, output, CHAIN, *pins)
    for (pin, receipt), report, snapshot in zip(selected, reports, snapshots):
        observation = dict(snapshot_ref=snapshot['reference'], owner_source=json.loads(snapshot['source']))
        slot, blockhash = pin['slot'], pin['blockhash']
        match = captured_owner_bank(output / pin['segment'], receipt, slot, blockhash, report, observation)
        require(match is not None, 'archived Bank differs from recovered publication')
        selected = report['bank_evidence']['selected']
        require(sorted(snapshot['pools'], key=lambda pool: pool['pool_id'])
                == sorted(selected['pools'], key=lambda pool: pool['pool_id']),
                'archived Bank pool state differs from recovered quote snapshot')
        check = verify_native_report(report, pin['archive_checksum'], CHAIN, slot, blockhash,
                                     base['chains'][0]['rpc_urls'][0], allow_witness_redirects=False)
        atomic_json(output / f'bank-{slot}.json', check)
    return pins


def diagnostics(root):
    events = {}
    for name in ('old', 'warm-router', 'parser', 'router'):
        path = root / name / 'process.log'
        if not path.exists():
            continue
        rows = []
        for line in path.read_bytes().splitlines():
            if not line.startswith(b'{'):
                continue
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            fields = event.get('fields', {})
            rows.append({k: event[k] for k in ('timestamp_ms', 'event', 'level') if k in event}
                        | {k: fields[k] for k in ('error_code', 'http_status', 'block_number') if k in fields})
        events[name] = rows[-32:]
    return events


def exercise(args, root, infra, base, report):
    output = args.output
    shutil.copyfile(root / 'validator/inputs.json', output / 'inputs.json')
    peer = Peer(root, [])
    old_cfg = configure(base, infra, root / 'old/state', 'agave-old')
    warm = consumer(root / 'warm-router', old_cfg, peer)
    wait_history(base['chains'][0]['rpc_urls'][0])
    print('Starting original owner and Router', flush=True)
    with running(args.parser, root / 'old', old_cfg) as owner:
        baseline(owner, old_cfg)
        with running(args.router, root / 'warm-router', warm) as router:
            await_http(router, lambda: get(warm, '/health/ready'), lambda r: r['http_status'] == 200,
                       time.monotonic() + 60, 'warm-ready')
            old = baseline(owner, old_cfg)
            atomic_json(output / 'original.json', old)
    pools = pools_by_protocol(old)
    expected = requests(pools)
    print('Waiting for lease expiry and clipping entire topic', flush=True)
    retention = report['retention'] = clip(infra, root, old)
    cfg = configure(base, infra, output / 'state', 'agave-new')
    cold = consumer(root / 'router', cfg, peer)
    require(not Path(cfg['state']['path']).exists() and not Path(cold['state']['path']).exists(),
            'expected empty owner and Router disks')
    print('Starting cold Router without owner', flush=True)
    oracle = Oracle()
    report['oracle'] = oracle.evidence
    with running(args.router, root / 'router', cold) as router:
        rejected = readiness(router, cold, peer, [req for req, _ in request_cases(pools)])
        report['peer_unavailable'] = peer.observations[-1]
        atomic_json(output / 'rejected.json', rejected)
        report['withdrawal'] = stage(rejected, expected, oracle, withdrawn=True)
        require(projection(infra) == retention['expired'] and watermark(infra) == retention['after'],
                'unexpected state change with owner absent')
        print('Starting cold owner and collecting adjacent Banks', flush=True)
        start = time.monotonic_ns()
        with running(args.parser, root / 'parser', cfg) as owner:
            floor = retention['expired']['floor']
            report['progress'] = {}
            first, pair = pair_samples(owner, cfg, cold, peer, floor, start, report['progress'])
            atomic_json(output / 'first-commit.json', first)
            atomic_json(output / 'pair.json', pair)
            print('Waiting for sealed Bank archives', flush=True)
            selected = sealed_pair(owner, output, pair)
    snapshots = [sample['snapshot'] for sample in pair]
    report['quotes'] = [stage([dict(row, owner_snapshot=sample['snapshot']) for row in sample['quotes']],
                              expected, oracle) for sample in pair]
    print('Verifying Kafka and native owner archives', flush=True)
    report['kafka'] = audit(infra, args.auditor, output, [sample['replica']['body'] for sample in pair],
                            args.bank_auditor, snapshots)
    report['first_commit'] = audit_first(infra, args.auditor, output, floor, first, snapshots[0])
    report['banks'] = replay(args, base, selected, snapshots)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    binaries = ('parser', 'router', 'auditor', 'bank_auditor', 'validator', 'plugin')
    for name in (*binaries, 'template', 'output'):
        parser.add_argument('--' + name.replace('_', '-'), type=Path, required=True)
    args = parser.parse_args()
    for name in (*binaries, 'template'):
        setattr(args, name, getattr(args, name).resolve(strict=True))
    args.output = args.output.resolve()
    args.output.mkdir(mode=0o700, parents=True)

    def identities():
        return {name: file_identity(getattr(args, name)) for name in binaries}

    report = dict(scope='SOLANA_LOCALNET_NATIVE_COLD_RECOVERY', production=False, mainnet_verified=False,
                  independent_witness=False, binaries=identities(), passed=False)
    try:
        with tempfile.TemporaryDirectory(dir='/tmp', prefix='xn') as tmp, Infrastructure(topics=(TOPIC,)) as infra:
            root = Path(tmp)
            with validator(root, args.template, args.validator, args.plugin) as base:
                try:
                    exercise(args, root, infra, base, report)
                finally:
                    report['diagnostics'] = diagnostics(root)
        require(report['binaries'] == identities(), 'changed acceptance binary')
        report['passed'] = True
    finally:
        atomic_json(args.output / 'report.json', report)


if __name__ == '__main__':
    main()

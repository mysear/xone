"""Read the two post-recovery native Bank commits from the loopback Kafka broker."""

from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess

from infrastructure import ROOT
from parser_field_evidence import require, uint
from parser_field_router import snapshot_key
from parser_stage1_solana_retained_pair import (
    OBSERVATION_SCOPE, PAYLOAD_PAIR_VERSION, native_topic_id, verify_pair_projection,
)
from parser_stage1_solana_sources import SOURCE_FIELDS
from r01_public_catalog_solana_rebuild import canonical_json_digest


TOPIC = 'canonical.solana-localnet.v1'
PROTO = ROOT / 'common/protoc/proto'


def check_snapshot(raw, sample):
    # The Go observer already checked canonical bytes and the exact SnapshotRef.
    # Decode the original payload independently for the fields outside that ref.
    text = subprocess.run(
        ['protoc', '--proto_path=' + str(PROTO), '--decode=dex.v1.JournalUnit', 'dex/v1/state.proto'],
        input=raw, stdout=subprocess.PIPE, check=True, timeout=15,
    ).stdout.decode()
    require(text.startswith('kind: "ONLINE_BASELINE_COMMIT"\nsnapshot {\n')
            and uint(sample['scope_pool_count'], 1)
            and text.count('\n  pools {\n') == sample['scope_pool_count'], 'cold Bank commit or pool count')
    gaps = []
    for item in re.findall(r'^  history_gaps \{\n(.*?)^  \}', text, re.M | re.S):
        fields = re.fullmatch(r'(?:    from: (\d+)\n)?    to: (\d+)\n    reason: "([A-Z_]+)"\n', item)
        require(fields, 'cold Bank history gap encoding')
        gaps.append({'from': int(fields[1] or 0), 'to': int(fields[2]), 'reason': fields[3]})
    require(len(gaps) == text.count('\n  history_gaps {\n')
            and snapshot_key(gaps) == snapshot_key(sample['history_gaps']), 'cold Bank history gaps')


def read_pair(directory):
    raw = (directory / 'receipt.json').read_bytes()
    receipt = json.loads(raw)
    topic_id = receipt['topic_id']
    require(uint(receipt['version'], PAYLOAD_PAIR_VERSION, PAYLOAD_PAIR_VERSION)
            and receipt['scope'] == OBSERVATION_SCOPE and native_topic_id(topic_id)
            and receipt['topic_sha256'] == sha256(TOPIC.encode()).hexdigest()
            and uint(receipt['partition'], 0, 0), 'cold Bank observer identity')
    return dict(topic_id=topic_id, receipt_sha256=sha256(raw).hexdigest(), units=receipt['units'])


def verify(directory, observations):
    receipt = read_pair(directory)
    first, second = receipt['units']
    before, after = first['reference'], second['reference']
    require(after['journal_seq'] == before['journal_seq'] + 1
            and after['block']['number_or_slot'] == before['block']['number_or_slot'] + 1
            and after['block']['parent_hash'] == before['block']['hash']
            and after['writer_epoch'] == before['writer_epoch']
            and first['producer_id'] == second['producer_id']
            and first['producer_epoch'] == second['producer_epoch']
            and first['next_offset'] + 1 == second['begin_offset'], 'nonconsecutive cold Bank commits')
    for name, unit, sample in zip(('first.pb', 'second.pb'), (first, second), observations, strict=True):
        cursor = sample['cursor']
        require(sample['ready'] is True and sample['chain_key'] == unit['reference']['block']['chain_key']
                == 'solana:localnet' and sample['topic_id'] == receipt['topic_id'] and cursor['topic'] == TOPIC
                and uint(cursor['partition'], 0, 0) and uint(unit['begin_offset'])
                and uint(cursor['offset'], unit['begin_offset'] + 3) and cursor['offset'] == unit['next_offset']
                and unit['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
                and snapshot_key(unit['reference']) == snapshot_key(sample['reference']), 'cold Bank Router cursor')
        payload = (directory / name).read_bytes()
        require(sha256(payload).hexdigest() == unit['unit_sha256'] == unit['commit_payload_sha256'],
                'cold Bank commit payload')
        check_snapshot(payload, sample)
    return receipt


def check_lineage(decoded, unit, snapshot, sample):
    require(snapshot_key(snapshot['reference']) == snapshot_key(unit['reference'])
            and snapshot_key(snapshot['history_gaps']) == snapshot_key(sample['history_gaps'])
            and len(snapshot['pools']) == sample['scope_pool_count'], 'cold Bank owner snapshot')
    source = json.loads(snapshot['source'])
    require(uint(source['version'], 1, 1) and source['kind'] == 'YELLOWSTONE_INDEPENDENT_VERSIONED_BANK',
            'cold Bank native owner')
    # Local validators may have no independent finalized witness. Compare it as
    # recorded, including null, without claiming mainnet source approval.
    projected = {key: source[key] for key in SOURCE_FIELDS}
    projected.update(bank_account_state=source['bank_account_state'],
                     finalized_witness=source.get('finalized_witness'))
    ordered = sorted(snapshot['pools'], key=lambda pool: pool['pool_id'])
    lineage = dict(source=projected, pool_state_sha256=canonical_json_digest(ordered))
    verify_pair_projection(decoded, unit, dict(source_lineage=lineage))


def collect(infra, auditor, directory, topic_id, references):
    require(native_topic_id(topic_id) and len(references) == 2, 'cold Bank observations')
    config = dict(version=1, timeout_ms=30000, allow_plaintext_development=True,
                  kafka=dict(brokers=[infra.broker], topic=TOPIC, expected_topic_id=topic_id,
                             security_protocol='PLAINTEXT', max_payload_bytes=64 << 20, max_tail_records=10000))
    directory.mkdir(mode=0o700)
    (directory / 'config.json').write_text(json.dumps(config))
    (directory / 'references.json').write_text(json.dumps(references))
    pair = directory / 'pair'
    subprocess.run([auditor, '--observe-solana-retained-pair', '--config', directory / 'config.json',
                    '--references', directory / 'references.json', '--out', pair], check=True, timeout=40)
    return pair


def audit_first(infra, auditor, output, floor, first_record, snapshot):
    """Bridge the clipped floor to the second quoted Bank, even if the Router missed the first commit."""
    quoted = read_pair(output / 'kafka' / 'pair')
    before, restored = floor['reference'], first_record['reference']
    left, right = quoted['units']
    require(floor['topic_id'] == quoted['topic_id']
            and snapshot_key(snapshot['reference']) == snapshot_key(left['reference'])
            and restored['journal_seq'] == before['journal_seq'] + 1 <= left['reference']['journal_seq']
            and restored['writer_epoch'] == left['reference']['writer_epoch'] > before['writer_epoch'],
            'cold Bank recovery floor')
    pair = collect(infra, auditor, output / 'kafka' / 'recovery', floor['topic_id'], [restored, right['reference']])
    receipt = read_pair(pair)
    first, last = receipt['units']
    payload = (pair / 'first.pb').read_bytes()
    require(receipt['topic_id'] == floor['topic_id'] and snapshot_key(last) == snapshot_key(right)
            and first['begin_offset'] == floor['next_offset'] + 1
            and snapshot_key(first['reference']) == snapshot_key(restored)
            and first['unit_kind'] == first_record['kind'] == 'ONLINE_BASELINE_COMMIT'
            and first['unit_sha256'] == first['commit_payload_sha256'] == sha256(payload).hexdigest()
            and sha256((pair / 'second.pb').read_bytes()).hexdigest() == right['commit_payload_sha256'],
            'cold Bank first retained commit')
    # A local disk with no watermark is reconciled to the external committed
    # floor by reconcile_finalized_bank_floor, not by the normal replay path.
    gap = {'from': before['block']['number_or_slot'] + 1, 'to': restored['block']['number_or_slot'] - 1,
           'reason': 'HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN'}
    gaps = floor['history_gaps'] + [gap]
    require(gap['from'] <= gap['to'] and snapshot_key(snapshot['history_gaps'][:len(gaps)]) == snapshot_key(gaps),
            'cold Bank first retained gap')
    check_snapshot(payload, dict(scope_pool_count=len(first_record['pools']), history_gaps=gaps))
    return dict(receipt, history_gaps=gaps)


def audit(infra, auditor: Path, output: Path, observations: list[dict],
          bank_auditor: Path, snapshots: list[dict]) -> dict:
    directory = output / 'kafka'
    pair = collect(infra, auditor, directory, observations[0]['topic_id'], [s['reference'] for s in observations])
    result = verify(pair, observations)
    projections = []
    for name, unit, snapshot, sample in zip(('first', 'second'), result['units'], snapshots,
                                             observations, strict=True):
        projection = directory / (name + '-source.json')
        with projection.open('xb') as stream:
            subprocess.run([bank_auditor, '--verify-committed-stream-source', pair / (name + '.pb'),
                            '--expected-unit-sha256', unit['unit_sha256']], stdout=stream, check=True, timeout=20)
        raw = projection.read_bytes()
        check_lineage(json.loads(raw), unit, snapshot, sample)
        projections.append(sha256(raw).hexdigest())
    return dict(result, source_reports_sha256=projections)

#!/usr/bin/env python3
"""Run the local empty-disk recovery scenarios against one frozen set of binaries."""
import argparse
from io import BytesIO
import json
import os
from pathlib import Path
import re
import subprocess
import sys

from infrastructure import KAFKA, KAFKA_JAVA_HOME
from parser_build_manifest import file_identity, is_hex, require, stream_identity, unique_object
from parser_field_sampler import atomic_json


HERE = Path(__file__).resolve().parent
GO_TEST = ('test_parser_kafka_loss_process.ParserKafkaLossProcessTests.'
           'test_go_empty_owner_recovers_from_projected_floor_and_continues_after_full_retention')
IMAGE = 'apache/kafka:3.9.1'
PROGRAMS = ('chain-parser-go', 'chain-parser-rust', 'dex-router', 'source-evidence', 'source-evidence-rust')


def retention(before, after, floor, first):
    topic = before['topic_id']
    end = before['latest']
    require(is_hex(topic, 32) and before['earliest'] == 0 and end > 0
            and after == dict(topic_id=topic, earliest=end, latest=end)
            and floor['topic_id'] == topic and 0 < floor['next_offset'] <= end
            and first['journal_seq'] == floor['reference']['journal_seq'] + 1
            and first['writer_epoch'] > floor['reference']['writer_epoch'], 'invalid cold recovery boundary')
    return dict(topic_id=topic, clipped_to=end, first_seq=first['journal_seq'])


def go_result(report, frozen):
    router = report['router']
    require(report['scope'] == 'LOCAL_CONTROLLED_GO_OWNER_PROJECTED_COLD_RECOVERY'
            and report['verdict'] == 'PASS' and report['pair_identity']['synthetic_reserves'] is True
            and report['parser_binary'] == frozen['chain-parser-go']
            and report['auditor_binary'] == frozen['source-evidence']
            and router['binary'] == frozen['dex-router'], 'wrong Go scenario or candidate')
    first, last = report['recovered'], report['continued']
    result = retention(report['before_retention'], report['after_retention'],
                       report['expired_projection'], first['reference'])
    require(router['replica']['native_topic_id'] == first['topic_id'] == last['topic_id'] == result['topic_id']
            and result['clipped_to'] < first['next_offset'] < last['next_offset']
            and first['kind'] == 'ONLINE_BASELINE_COMMIT' and last['kind'] == 'BLOCK_COMMIT'
            and last['reference']['journal_seq'] == result['first_seq'] + 1, 'missing Go continuation')
    denied = router['before_owner']['quotes']
    require(len(denied) == 4 and all(row['response']['http_status'] == 503 for row in denied),
            'missing Go withdrawal')
    for label in ('recovered', 'continued'):
        quotes = router[label]['quotes']
        require(len(quotes) == 4 and all(row['response']['http_status'] == 200
                and row['response']['body']['snapshotRef'] == report[label]['reference'] for row in quotes),
                'missing Go quotes on committed view')
    return dict(result, last_seq=last['reference']['journal_seq'], withdrawn=len(denied), quotes=8)


def native_result(report, frozen):
    expected = dict(parser=frozen['chain-parser-rust'], auditor=frozen['source-evidence'],
                    bank_auditor=frozen['source-evidence-rust'], router=frozen['dex-router'],
                    validator=frozen['validator'], plugin=frozen['plugin'])
    require(report['scope'] == 'SOLANA_LOCALNET_NATIVE_COLD_RECOVERY' and report['passed'] is True
            and report['production'] is report['mainnet_verified'] is report['independent_witness'] is False
            and report['binaries'] == expected, 'wrong local Agave scenario or candidate')
    clip, first, kafka = report['retention'], report['first_commit'], report['kafka']
    start, end = first['units']
    result = retention(clip['before'], clip['after'], clip['expired']['floor'], start['reference'])
    left, right = kafka['units']
    prev, nxt = left['reference'], right['reference']
    require(first['topic_id'] == kafka['topic_id'] == result['topic_id']
            and start['begin_offset'] == result['clipped_to'] and start['unit_kind'] == 'ONLINE_BASELINE_COMMIT'
            and prev['journal_seq'] >= result['first_seq'] and prev['journal_seq'] + 1 == nxt['journal_seq']
            and prev['block']['number_or_slot'] + 1 == nxt['block']['number_or_slot']
            and prev['block']['hash'] == nxt['block']['parent_hash']
            and prev['writer_epoch'] == nxt['writer_epoch'] == start['reference']['writer_epoch']
            and end == right
            and report['withdrawal']['withdrawn'] == 16, 'invalid Bank recovery')
    for unit, stage, bank in zip(kafka['units'], report['quotes'], report['banks'], strict=True):
        ref = unit['reference']
        require(bank['slot'] == ref['block']['number_or_slot'] and bank['blockhash'] == ref['block']['hash']
                and len(stage['rows']) == 16 and all(row['snapshot_ref'] == ref
                and row['deltas'] == ['0'] * len(row['tokens']) and len(row['tokens']) in (2, 3)
                for row in stage['rows']), 'invalid Bank quote comparison')
    return dict(result, last_seq=nxt['journal_seq'], withdrawn=16, quotes=32)


def run(args):
    output = args.output.resolve()
    output.mkdir(parents=True, mode=0o700)
    paths = {name: (args.bin_dir / name).resolve(strict=True) for name in PROGRAMS}
    paths.update(validator=args.validator.resolve(strict=True), plugin=args.plugin.resolve(strict=True))
    template = args.template.resolve(strict=True)
    require((KAFKA / 'bin/kafka-storage.sh').is_file(), 'set XONE_AUTHORITY_KAFKA_HOME to local Kafka 4.2')
    version = subprocess.check_output([KAFKA / 'bin/kafka-topics.sh', '--version'], text=True,
                                      env=dict(os.environ, JAVA_HOME=KAFKA_JAVA_HOME)).strip()
    require(re.match(r'^4\.2\.\d+\b', version), 'local Kafka 4.2 required')

    def identities():
        return {name: file_identity(path) for name, path in paths.items()}

    frozen = identities()
    atomic_json(output / 'binaries.json', frozen)
    results = {}
    for case in ('go42', 'go39', 'native42'):
        print(f'Starting {case}', flush=True)
        dest = output / case
        env = dict(os.environ, XONE_AUTHORITY_KAFKA_HOME=str(KAFKA.resolve()))
        native = case == 'native42'
        if native:
            command = [HERE / 'native_cold_recovery.py', '--parser', paths['chain-parser-rust'],
                       '--router', paths['dex-router'], '--auditor', paths['source-evidence'],
                       '--bank-auditor', paths['source-evidence-rust'], '--template', template,
                       '--validator', paths['validator'], '--plugin', paths['plugin'], '--output', dest]
        else:
            # Infrastructure selects Docker only when no native storage tool exists.
            if case == 'go39':
                env.update(XONE_AUTHORITY_KAFKA_HOME=os.devnull, XONE_AUTHORITY_KAFKA_IMAGE=IMAGE)
            env.update(XONE_PARSER_KAFKA_COLD_TEST='1', XONE_KAFKA_COLD_PAIR_IDENTITY='1',
                       XONE_KAFKA_COLD_GO_PARSER=str(paths['chain-parser-go']),
                       XONE_KAFKA_COLD_SOURCE_EVIDENCE=str(paths['source-evidence']),
                       XONE_KAFKA_COLD_ROUTER=str(paths['dex-router']), XONE_KAFKA_COLD_ARTIFACTS=str(dest))
            env['PYTHONPATH'] = os.pathsep.join(filter(None, [str(HERE / 'tests'), env.get('PYTHONPATH')]))
            command = ['-m', 'unittest', '-v', GO_TEST]
        subprocess.run([sys.executable, '-B', *command], env=env, cwd=HERE, check=True)
        require(identities() == frozen, 'candidate changed during ' + case)
        path = dest / ('report.json' if native else 'summary.json')
        data = path.read_bytes()
        report = json.loads(data, object_pairs_hook=unique_object)
        result = (native_result if native else go_result)(report, frozen)
        require(all(other['topic_id'] != result['topic_id'] for other in results.values()), 'reused topic')
        results[case] = dict(result, report=stream_identity(BytesIO(data)), kafka=IMAGE if case == 'go39' else version)
    atomic_json(output / 'summary.json', dict(scope='LOCAL_CONTROLLED_COLD_RECOVERY', production=False,
                                              mainnet_verified=False, binaries=frozen, cases=results, passed=True))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ('bin-dir', 'template', 'validator', 'plugin', 'output'):
        parser.add_argument('--' + option, type=Path, required=True)
    run(parser.parse_args())

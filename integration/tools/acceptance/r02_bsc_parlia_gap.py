#!/usr/bin/env python3
"""Verify BSC Parser restart, signed head rotation and offline-window backfill."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from dataclasses import replace
import json
from pathlib import Path
import re
import secrets
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener

from configuration import config_for
from current_v2_evidence import PARLIA_OWNER_EVIDENCE, pairs, sha
from public_rpc_smoke import rpc
from r01_public_catalog import require
from r01_public_catalog_evm_process import free_port
from r02_public_factory_process import (
    CASES, capture_rpc_batch, check_exact_out, exact_in, prefetch_receipts,
    proxy, quote, rpc_request_key, start, stop, wait,
)


OLD_ANCHOR, NEW_ANCHOR = 136535000, 136536000
OLD_HEAD, NEW_HEAD = 136537158, 136537166
PUBLICNODE = 'https://bsc-rpc.publicnode.com'
OWNER_PREFIX = '/internal/chains/evm:56'
OWNER_JSON_LIMIT = 128 << 20
EVIDENCE_LIMIT = 64 << 20
METADATA_LIMIT = 128 << 10
OWNER_FILES = {
    'owner-unit.json': OWNER_JSON_LIMIT,
    'owner-receipt.json': METADATA_LIMIT,
    'parlia-evidence.json': EVIDENCE_LIMIT,
}


def owner_json(raw):
    value = json.loads(raw, object_pairs_hook=pairs)
    require(isinstance(value, dict), 'PARLIA_OWNER_JSON')
    return value


def owner_json_bytes(value):
    return (json.dumps(value, separators=(',', ':')) + '\n').encode()


def read_owner_artifact(path, limit):
    require(path.is_file() and not path.is_symlink() and path.stat().st_size <= limit, 'PARLIA_OWNER_ARTIFACT')
    with path.open('rb') as source:
        raw = source.read(limit + 1)
    require(0 < len(raw) <= limit, 'PARLIA_OWNER_ARTIFACT_SIZE')
    return raw


class OwnerNoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def authenticated_owner_get(opener, owner, token, suffix, limit):
    request = Request(owner + OWNER_PREFIX + suffix, headers={'Authorization': 'Bearer ' + token})
    with opener.open(request, timeout=15) as response:
        require(response.status == 200, 'PARLIA_OWNER_HTTP')
        body = response.read(limit + 1)
    require(0 < len(body) <= limit, 'PARLIA_OWNER_HTTP_SIZE')
    return body


def is_owner_digest(value):
    return isinstance(value, str) and re.fullmatch('[0-9a-f]{64}', value) is not None


def owner_artifact_binding(unit, receipt, evidence, root, commit_id):
    ref = unit['snapshot']['reference']
    source = owner_json(unit['snapshot']['source'])
    proof = receipt['payload']
    raw = proof['Raw']
    owner = raw['Owner']
    require(is_owner_digest(commit_id) and receipt['commit_id'] == proof['CommitID'] == commit_id
            and receipt['key'] == 'online-replay/' + sha(f'{PARLIA_OWNER_EVIDENCE}/{commit_id}'.encode())
            and unit['kind'] == receipt['kind'] and unit['kind'] in ('ONLINE_BASELINE_COMMIT', 'BLOCK_COMMIT')
            and ref == receipt['reference'] == proof['Reference']
            and ref['owner_service'] == 'chain-parser-go' and ref['block']['chain_key'] == 'evm:56',
            'PARLIA_OWNER_RECEIPT_BINDING')
    require(set(source) == {'version', 'kind', 'original_source', 'trust_root', 'archive_id', 'evidence_sha256'}
            and type(source['version']) is int and source['version'] == 1 and source['trust_root'] == root
            and isinstance(source['original_source'], str)
            and proof['Kind'] == proof['DecoderVersion'] == source['kind'] == PARLIA_OWNER_EVIDENCE
            and not any(proof.get(field) for field in ('Pins', 'Groups', 'Intent'))
            and raw['Digest'] == source['evidence_sha256'] == owner['Hash'] == sha(evidence)
            and raw['ID'] == source['archive_id']
            and raw['Bytes'] == len(evidence) and owner['Chain'] == 'evm:56'
            and owner['ProviderID'] == PARLIA_OWNER_EVIDENCE
            and type(owner['Height']) is int and owner['Height'] >= ref['block']['number_or_slot'],
            'PARLIA_OWNER_EVIDENCE_BINDING')
    owner_digest = sha(json.dumps({name: owner[name] for name in ('Chain', 'Height', 'Hash', 'ProviderID')},
                                  separators=(',', ':')).encode())
    require(raw['ID'] == owner_digest, 'PARLIA_OWNER_ARCHIVE_ID')
    return ref, source


def verify_owner_directory(directory, verifier, root, commit_id):
    manifest = owner_json(read_owner_artifact(directory / 'owner-capture.json', METADATA_LIMIT))
    require(type(manifest['version']) is int and manifest['version'] == 1
            and manifest['scope'] == 'BSC_PARLIA_COMMITTED_OWNER_SAMPLE'
            and manifest['trust_root'] == root and manifest['commit_id'] == commit_id
            and set(manifest['files_sha256']) == set(OWNER_FILES), 'PARLIA_OWNER_MANIFEST')
    artifacts = {name: read_owner_artifact(directory / name, limit) for name, limit in OWNER_FILES.items()}
    require({name: sha(data) for name, data in artifacts.items()} == manifest['files_sha256'],
            'PARLIA_OWNER_ARTIFACT_CHANGED')
    unit, receipt = (owner_json(artifacts[name]) for name in ('owner-unit.json', 'owner-receipt.json'))
    ref, source = owner_artifact_binding(unit, receipt, artifacts['parlia-evidence.json'], root, commit_id)
    require(ref == manifest['reference'], 'PARLIA_OWNER_MANIFEST_REF')
    with tempfile.TemporaryFile() as output:
        process = subprocess.run([
            str(verifier), '--verify-parlia-owner', str(directory / 'owner-unit.json'),
            '--parlia-evidence', str(directory / 'parlia-evidence.json'),
            '--parlia-anchor', root, '--expected-commit-id', commit_id,
        ], stdout=output, stderr=subprocess.DEVNULL, timeout=120)
        require(process.returncode == 0, 'PARLIA_OWNER_INDEPENDENT_VERIFICATION')
        output.seek(0)
        report_bytes = output.read(METADATA_LIMIT + 1)
    require(len(report_bytes) <= METADATA_LIMIT, 'PARLIA_OWNER_VERIFIER_SIZE')
    report = owner_json(report_bytes)
    require(report['scope'] == 'OFFLINE_PARLIA_OWNER_FINALITY'
            and report['commit_id'] == commit_id and report['reference'] == ref
            and report['trust_root'] == root and report['archive_id'] == source['archive_id']
            and report['evidence_sha256'] == source['evidence_sha256']
            and report['finality']['finalized']['height'] >= ref['block']['number_or_slot']
            and all(sha(read_owner_artifact(directory / name, limit)) == manifest['files_sha256'][name]
                    for name, limit in OWNER_FILES.items()), 'PARLIA_OWNER_VERIFIER_BINDING')
    return report


def capture_committed_owner(owner, token_file, directory, verifier, root, expected_commit, timeout):
    origin = urlsplit(owner)
    require(origin.hostname and not (origin.username or origin.password or origin.query or origin.fragment)
            and origin.path in ('', '/') and (origin.scheme == 'https' or origin.scheme == 'http'
                                               and origin.hostname in ('localhost', '127.0.0.1', '::1')),
            'PARLIA_OWNER_URL')
    owner = owner.rstrip('/')
    token = read_owner_artifact(token_file, 4096).decode('ascii').strip()
    require(token and not any(character.isspace() for character in token), 'PARLIA_OWNER_TOKEN')
    opener = build_opener(ProxyHandler({}), OwnerNoRedirect())
    policy = owner_json(authenticated_owner_get(opener, owner, token, '/source-evidence', METADATA_LIMIT))
    require(policy['enabled'] is True and policy['confirmation_policy'] == 'PINNED_PARLIA_FINALITY'
            and policy['block_integrity_profile'] == 'known-evm-native-commitments-v2', 'PARLIA_OWNER_POLICY')
    deadline = time.monotonic() + timeout
    while True:
        status = owner_json(authenticated_owner_get(opener, owner, token, '/status', METADATA_LIMIT))
        if status['ready'] is True:
            reference = status['snapshot_ref']
            sequence = reference['journal_seq']
            require(type(sequence) is int and sequence > 0, 'PARLIA_OWNER_SEQUENCE')
            try:
                exported = owner_json(authenticated_owner_get(opener, owner, token, f'/parlia-owner/{sequence}',
                                                               OWNER_JSON_LIMIT))
            except HTTPError as error:
                if error.code != 409:
                    raise
                with error:
                    require(error.read(128).strip() == b'OWNER_UNIT_NOT_CURRENT', 'PARLIA_OWNER_EXPORT_CONFLICT')
            else:
                require(set(exported) == {'unit', 'receipt'}
                        and exported['unit']['snapshot']['reference'] == reference, 'PARLIA_OWNER_HEAD_CHANGED')
                break
        require(time.monotonic() < deadline, 'PARLIA_OWNER_CAPTURE_TIMEOUT')
        time.sleep(0.2)
    unit, receipt = exported['unit'], exported['receipt']
    commit = receipt['commit_id']
    require(expected_commit is None or commit == expected_commit, 'PARLIA_OWNER_COMMIT_PIN')
    source = owner_json(unit['snapshot']['source'])
    require(is_owner_digest(source['archive_id']), 'PARLIA_OWNER_ARCHIVE_ID')
    evidence = authenticated_owner_get(opener, owner, token, '/parlia-evidence/' + source['archive_id'], EVIDENCE_LIMIT)
    ref, _ = owner_artifact_binding(unit, receipt, evidence, root, commit)
    files = {'owner-unit.json': owner_json_bytes(unit), 'owner-receipt.json': owner_json_bytes(receipt),
             'parlia-evidence.json': evidence}
    directory.mkdir(mode=0o700)
    for name, data in files.items():
        (directory / name).write_bytes(data)
    manifest = dict(version=1, scope='BSC_PARLIA_COMMITTED_OWNER_SAMPLE', reference=ref, trust_root=root,
                    owner_origin_sha256=sha(owner.encode()), commit_id=commit,
                    files_sha256={name: sha(data) for name, data in files.items()})
    (directory / 'owner-capture.json').write_bytes(owner_json_bytes(manifest))
    report = verify_owner_directory(directory, verifier, root, commit)
    (directory / 'verification.json').write_bytes(owner_json_bytes(report))
    return report


def signed_windows(directory, sources, verifier):
    def read(endpoint, heights):
        rows = capture_rpc_batch(endpoint, [
            ('eth_getBlockByNumber', [hex(height), False]) for height in heights
        ])
        require([int(row['number'], 16) for row in rows] == list(heights),
                'PARLIA_HEADER_CAPTURE_HEIGHT')
        return rows

    def batch(first):
        heights = range(first, min(first + 10, NEW_HEAD + 3))
        for endpoint in (PUBLICNODE, *sources):
            try:
                return read(endpoint, heights)
            except ValueError:
                continue
        raise RuntimeError(f'PARLIA_HEADER_CAPTURE_FAILED at {first}')

    with ThreadPoolExecutor(max_workers=3) as workers:
        witnesses = list(workers.map(lambda endpoint: read(endpoint, (OLD_ANCHOR, NEW_ANCHOR)),
                                     (*sources, PUBLICNODE)))
        anchors = [row['hash'] for row in witnesses[0]]
        require(all([row['hash'] for row in witness] == anchors for witness in witnesses),
                'PARLIA_TRUST_ANCHOR_DISAGREEMENT')
        headers = [row for group in workers.map(batch, range(OLD_ANCHOR, NEW_HEAD + 3, 10))
                   for row in group]

    def prove(name, anchor_height, head, anchor_hash, previous=()):
        path = directory / f'{name}.ndjson'
        selected = headers[anchor_height - OLD_ANCHOR:head + 3 - OLD_ANCHOR]
        path.write_text(''.join(json.dumps(row, separators=(',', ':')) + '\n' for row in selected))
        config = dict(anchor_hash=anchor_hash, proof_file=str(path))
        result = subprocess.check_output([str(verifier), '--headers', str(path),
                                          '--anchor', anchor_hash, *previous], timeout=30)
        ref = headers[head - OLD_ANCHOR]
        require(json.loads(result)['finalized'] == dict(height=head, hash=ref['hash']),
                'PARLIA_HEAD_NOT_FINALIZED')
        return config, ref

    old, old_ref = prove('old', OLD_ANCHOR, OLD_HEAD, anchors[0])
    new, new_ref = prove('new', NEW_ANCHOR, NEW_HEAD, anchors[1],
                         ('--previous-headers', old['proof_file'], '--previous-anchor', anchors[0]))
    return old, old_ref, new, new_ref


def reference_reserves(case, block_hash):
    params = [dict(to=case.static_pool['id'], data='0x0902f1ac'),
              dict(blockHash=block_hash, requireCanonical=True)]
    rows = [rpc(endpoint, 'eth_call', params) for endpoint in case.sources]
    require(len(rows[0]) == 194 and rows[0] == rows[1], 'PARLIA_RESERVE_DISAGREEMENT')
    return int(rows[0][2:66], 16), int(rows[0][66:130], 16)


def check_quotes(router, token, case, snapshot, reserves):
    pool = case.static_pool
    multiplier = pool['fee_denominator'] - pool['fee_numerator']
    amount = 10**18
    checks = []
    for sell, buy, reserve_in, reserve_out in (
        (pool['token0'], pool['token1'], *reserves),
        (pool['token1'], pool['token0'], *reversed(reserves)),
    ):
        output = amount * multiplier * reserve_out // (reserve_in * pool['fee_denominator'] + amount * multiplier)
        require(0 < output < reserve_out, 'PARLIA_REFERENCE_OUTPUT')
        divisor = (reserve_out - output) * multiplier
        required = (reserve_in * pool['fee_denominator'] * output + divisor - 1) // divisor
        response = quote(router, token, case, sell, buy, str(amount), str(output), [pool['id']])
        require(response['snapshotRef'] == snapshot, 'PARLIA_QUOTE_SNAPSHOT')
        checks.append((sell, buy, (required, output), [pool['id']]))
    check_exact_out(router, token, case, snapshot, checks)


def run(directory, parser_binary, router_binary, verifier):
    case = CASES['bsc-v3-recovery']
    old, old_ref, new, new_ref = signed_windows(directory, case.sources, verifier)
    old_reserves = reference_reserves(case, old_ref['hash'])
    new_reserves = reference_reserves(case, new_ref['hash'])
    recorded = prefetch_receipts(replace(case, probe_height=OLD_HEAD, quote_height=NEW_HEAD))
    for responses in recorded.values():
        # Supply the captured receipt set as a block response. The Parser
        # verifies the body and receipt commitments from both sources.
        for block_height in range(OLD_HEAD, NEW_HEAD + 1):
            block = responses[rpc_request_key('eth_getBlockByNumber', [hex(block_height), False])]
            receipts = [responses[rpc_request_key('eth_getTransactionReceipt', [tx])]
                        for tx in block['transactions']]
            responses[rpc_request_key('eth_getBlockReceipts', [block['hash']])] = receipts
        # This bounded archive starts at OLD_HEAD. Block one stays unavailable
        # so the worker can retry the previous gap and process the outage range.
        responses[rpc_request_key('eth_getBlockByNumber', ['0x1', False])] = None
    token = secrets.token_urlsafe(32)
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    source_status = f'{parser}/internal/chains/{case.chain}/source-status'
    quote_options = f'{router}/v1/quote-options'
    base = dict(key=case.chain, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=case.genesis, confirmation_tag='finalized', auto_reorg_window=8)

    def scope(snapshot):
        return next((chain for chain in snapshot['chains'] if chain['chainKey'] == case.chain), {})

    def ready(snapshot, head, block):
        chain = scope(snapshot)
        return (chain.get('ready') and chain['snapshotRef']['block']['number_or_slot'] == head
                and chain['snapshotRef']['block']['hash'] == block['hash']
                and {pool['poolId'] for pool in chain['pools'] if pool['available']} == {case.static_pool['id']})

    height = OLD_HEAD
    with ExitStack() as stack:
        readers = [proxy(stack, endpoint, lambda: height, recorded[endpoint]) for endpoint in case.sources]
        parser_config = config_for('chain-parser-go', directory / 'parser', token, parser_port)
        parser_config['history']['enabled'] = False
        parser_config['journal'].update(poll_interval_ms=4000, request_timeout_ms=30000)
        parser_config['chains'] = [dict(base, rpc_urls=readers, pools=[case.static_pool],
                                       block_integrity='known-evm-native-commitments-v2',
                                       receipts_mode='bulk-auto', parlia_finality=old,
                                       native_proof=dict(max_bytes=64 << 20, max_headers=64,
                                                         max_window_blocks=16, max_transactions=4096,
                                                         max_lookahead=32))]
        owner = start(stack, 'chain-parser-go', parser_config, directory / 'parser', parser_binary)
        router_config = config_for('dex-router', directory / 'router', token, router_port)
        router_config['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_config['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        replica = start(stack, 'dex-router', router_config, directory / 'router', router_binary)
        before = scope(wait(replica, quote_options, token,
                            lambda result: ready(result, OLD_HEAD, old_ref)))['snapshotRef']
        check_quotes(router, token, case, before, old_reserves)
        stop(owner)
        wait(replica, quote_options, token, lambda result: not scope(result).get('ready'), timeout=30)
        absent = exact_in(router, token, case, case.static_pool['token0'], case.static_pool['token1'], str(10**18), 1)
        require(absent['status'] == 503 and absent['body']['error'] == 'CHAIN_NOT_READY',
                'PARLIA_QUOTE_SERVED_DURING_OUTAGE')

        height = NEW_HEAD
        parser_config['history']['enabled'] = True
        parser_config['chains'][0]['parlia_finality'] = new
        owner = start(stack, 'chain-parser-go', parser_config, directory / 'parser', parser_binary)
        after = scope(wait(replica, quote_options, token,
                           lambda result: ready(result, NEW_HEAD, new_ref)))['snapshotRef']
        require(after['online_generation'] > before['online_generation']
                and after['journal_seq'] > before['journal_seq'], 'PARLIA_REUSED_OWNER_FENCE')
        check_quotes(router, token, case, after, new_reserves)

        def outage_covered(result):
            covered = (result.get('history', {}).get('Queue', {}).get('Covered') or [])
            return any(item['from'] == OLD_HEAD + 1 and item['to'] == NEW_HEAD - 1 for item in covered)

        history = wait(owner, source_status, token, outage_covered, timeout=180)['history']['Queue']
        still_ready = scope(wait(replica, quote_options, token,
                                 lambda result: ready(result, NEW_HEAD, new_ref)))['snapshotRef']
        require(still_ready == after, 'PARLIA_HISTORY_CHANGED_ONLINE_SNAPSHOT')
        check_quotes(router, token, case, still_ready, new_reserves)
        print(json.dumps(dict(old=before, recovered=after, covered=history['Covered'],
                              fact_blocks=history['FactBlocks'])), flush=True)


if __name__ == '__main__':
    arguments = argparse.ArgumentParser(description=__doc__)
    for binary in ('parser', 'router', 'verifier'):
        arguments.add_argument(f'--{binary}-bin', type=Path)
    owner_mode = arguments.add_mutually_exclusive_group()
    owner_mode.add_argument('--capture-owner', help='authenticated BSC Parser base URL')
    owner_mode.add_argument('--replay-owner-directory', type=Path, help='independently verify a retained owner export')
    arguments.add_argument('--capture-directory', type=Path, help='new private directory for a committed owner sample')
    arguments.add_argument('--owner-token-file', type=Path, help='file containing the owner API bearer token')
    arguments.add_argument('--source-evidence-bin', type=Path, help='source-evidence binary for owner verification')
    arguments.add_argument('--trust-anchor', help='independently pinned BSC Parlia epoch hash')
    arguments.add_argument('--expected-commit-id', help='canonical commit ID pinned outside the retained export')
    arguments.add_argument('--capture-timeout', type=int, default=30)
    options = arguments.parse_args()
    if options.capture_owner or options.replay_owner_directory:
        if not options.source_evidence_bin or not re.fullmatch(r'0x[0-9a-fA-F]{64}', options.trust_anchor or ''):
            arguments.error('owner capture and replay require --source-evidence-bin and --trust-anchor')
        if options.expected_commit_id is not None and not is_owner_digest(options.expected_commit_id):
            arguments.error('--expected-commit-id requires a lowercase SHA-256 hex digest')
        root = options.trust_anchor.lower()
        verifier = options.source_evidence_bin.resolve(strict=True)
        if options.capture_owner:
            if not options.capture_directory or not options.owner_token_file or not 1 <= options.capture_timeout <= 300:
                arguments.error('--capture-owner requires --capture-directory, --owner-token-file and timeout within 1 to 300 seconds')
            report = capture_committed_owner(options.capture_owner, options.owner_token_file,
                                             options.capture_directory.resolve(), verifier, root,
                                             options.expected_commit_id, options.capture_timeout)
        else:
            if options.expected_commit_id is None:
                arguments.error('--replay-owner-directory requires --expected-commit-id')
            report = verify_owner_directory(options.replay_owner_directory.resolve(strict=True), verifier, root,
                                            options.expected_commit_id)
        print(json.dumps(report, indent=2))
    else:
        if not all((options.parser_bin, options.router_bin, options.verifier_bin)):
            arguments.error('the restart and gap regression requires --parser-bin, --router-bin and --verifier-bin')
        with tempfile.TemporaryDirectory(prefix='xone-bsc-parlia-gap-') as workspace:
            run(Path(workspace), options.parser_bin.resolve(), options.router_bin.resolve(),
                options.verifier_bin.resolve())

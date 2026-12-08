#!/usr/bin/env python3
"""Verify normal Parser publishers and the Router with private PG/Kafka mTLS."""

import argparse
from contextlib import ExitStack
import copy
from hashlib import sha256
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from configuration import config_for, save_config
from parser_field_sampler import atomic_json
from r01_public_catalog_solana_process import archived_live_bank_inputs, free_port, make_configs, read_http
from r01_public_catalog_solana_rebuild import require
from r04_solana_head_first_recovery import RecoveryBankRPC, await_http, running
from reorg_smoke import Chain, GENESIS, POOL, TOKEN0, TOKEN1
from tls_authority_fixture import TLSAuthorityFixture


def endpoint(stack, server):
    stack.callback(server.server_close)
    stack.callback(server.shutdown)
    return f'http://127.0.0.1:{server.server_port}'


def parser_config(config, fixture, role):
    config['history']['enabled'] = False
    config['startup']['max_baseline_age_ms'] = 120_000
    config['journal'].update(transport='kafka', source_urls=[], request_timeout_ms=8000)
    config['journal']['kafka'].update(fixture.kafka_fields(role), transaction_timeout_ms=5000)
    config['control'].update(fixture.control_fields(role), lease_ttl_ms=30000,
                             renewal_ms=2000, min_commit_remaining_ms=8000)


def check_config(binary, directory, config, expected):
    path = save_config(directory, config)
    process = subprocess.run([binary, '--config', path, '--check-config'], stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, timeout=15, text=True)
    if expected is None:
        require(process.returncode == 0, f'{directory.name}:secure-config-rejected')
    else:
        require(process.returncode != 0 and expected in process.stdout,
                f'{directory.name}:invalid-security-profile-accepted')


def status(process, config, chain, label, matches):
    token = config['api']['auth_token']
    address = config['api']['listen']
    url = f'http://{address}/internal/chains/{chain}/status'

    def ready(response):
        body = response.get('body') or {}
        ref = body.get('snapshot_ref')
        return response['http_status'] == 200 and body.get('ready') is True and ref and matches(ref)

    body = await_http(process, lambda: read_http(url, token, timeout=1), ready,
                      time.monotonic() + 35, label)
    return body['snapshot_ref']


def exercise(binaries, root, stack, inputs, infra):
    evm = Chain()
    bank = RecoveryBankRPC('cpmm', **inputs)
    bank.advance(1)
    evm_rpc = endpoint(stack, evm.provider(False))
    bank_rpc = endpoint(stack, bank.serve())
    token = secrets.token_urlsafe(32)
    go = config_for('chain-parser-go', root / 'go', token, free_port())
    go['chains'][0].update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=[evm_rpc],
                           pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                                       fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])])
    configs = make_configs(bank, root, bank_rpc, free_port(), free_port(), token)
    rust, router = configs['parser'], configs['router']
    parser_config(go, infra, 'go')
    parser_config(rust, infra, 'rust')
    router['chains'].append(dict(copy.deepcopy(go['chains'][0]), rpc_urls=[], pools=[]))
    router['journal'].update(transport='kafka', request_timeout_ms=8000)
    router['journal']['source_urls'].append('http://' + go['api']['listen'])
    router['journal']['source_auth_tokens'].update({url: token for url in router['journal']['source_urls']})
    router['journal']['kafka'].update(infra.kafka_fields('router'), transaction_timeout_ms=5000)
    router['control']['min_commit_remaining_ms'] = 8000
    evm_chain = go['chains'][0]['key']
    solana_chain = rust['chains'][0]['key']
    profiles = {'go': go, 'rust': rust, 'router': router}
    for role, config in profiles.items():
        check_config(binaries[role], root / f'{role}-valid', config, None)
        mixed = copy.deepcopy(config)
        mixed['journal']['kafka']['allow_plaintext_development'] = True
        check_config(binaries[role], root / f'{role}-mixed', mixed, 'CONFIG_CONSTRAINT_VIOLATION')
        if role in ('go', 'rust'):
            mixed_pg = copy.deepcopy(config)
            mixed_pg['control']['allow_plaintext_development'] = True
            expected = {'go': 'CONTROL_PLAINTEXT_PROFILE', 'rust': 'CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED'}
            check_config(binaries[role], root / f'{role}-mixed-pg', mixed_pg, expected[role])

    owners = {role: stack.enter_context(running(str(binaries[role]), root / role, profiles[role]))
              for role in ('go', 'rust')}
    chains = {'go': evm_chain, 'rust': solana_chain}
    initial = {role: status(owners[role], profiles[role], chain, f'{role}-owner-initial', lambda _: True)
               for role, chain in chains.items()}
    replica = stack.enter_context(running(str(binaries['router']), root / 'router', router))
    for role, chain in chains.items():
        status(replica, router, chain, f'{role}-router-initial', lambda ref: ref == initial[role])

    evm.head += 2
    bank.advance(1)
    anchor = {'go': (evm.head, evm.block(evm.head)['hash']), 'rust': (bank.slot, bank.block['blockhash'])}
    current = {}
    for role, chain in chains.items():
        def matches(ref):
            block = ref['block']
            return (block['number_or_slot'], block['hash']) == anchor[role] and ref['journal_seq'] > initial[role]['journal_seq']

        current[role] = status(owners[role], profiles[role], chain, f'{role}-owner-advanced', matches)
        status(replica, router, chain, f'{role}-router-advanced', lambda ref: ref == current[role])
    return {'initial': initial, 'advanced': current}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for role in ('go', 'rust', 'router'):
        parser.add_argument(f'--{role}', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    args = parser.parse_args()
    binaries = {role: getattr(args, role).resolve(strict=True) for role in ('go', 'rust', 'router')}
    identities = {role: sha256(path.read_bytes()).hexdigest() for role, path in binaries.items()}
    with tempfile.TemporaryDirectory(prefix='xone-parser-tls-process-') as temp, ExitStack() as stack:
        infra = stack.enter_context(TLSAuthorityFixture())
        inputs = stack.enter_context(archived_live_bank_inputs())
        observations = exercise(binaries, Path(temp), stack, inputs, infra)
    require(all(sha256(path.read_bytes()).hexdigest() == identities[role] for role, path in binaries.items()),
            'binary-changed-during-transport-acceptance')
    args.output.parent.mkdir(parents=True, exist_ok=True)
    atomic_json(args.output, {'scope': 'LOCAL_CONTROLLED_MTLS', 'verdict': 'PASS',
                              'binary_sha256': identities, **observations})
    print(json.dumps({'verdict': 'PASS', 'scope': 'LOCAL_CONTROLLED_MTLS', 'roles': sorted(binaries)}))


if __name__ == '__main__':
    main()

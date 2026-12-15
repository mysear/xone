#!/usr/bin/env python3
"""Exercise quote-driven pool admission with the normal Go owner and Router."""

import argparse
from contextlib import ExitStack
from hashlib import sha256
import json
from pathlib import Path
import secrets
import tempfile

from configuration import config_for
from parser_field_sampler import atomic_json
from parser_tls_process import endpoint, origin, parser_config, recovery_sources, status, tls_context, verified_http
from r01_public_catalog_solana_process import free_port, read_http
from r01_public_catalog_solana_rebuild import require
from r04_solana_head_first_recovery import running
from reorg_smoke import Chain, GENESIS, TOKEN0, TOKEN1
from tls_authority_fixture import CHAINS, TLSAuthorityFixture


CHAIN = CHAINS['go']
SCOPE = 'LOCAL_CONTROLLED_QUOTE_SCOPE_MTLS'


def owner_scope(config, context, reference, expected):
    reply = verified_http(f'{origin(config)}/internal/chains/{CHAIN}/baseline', config['api']['auth_token'], context)
    require(reply['http_status'] == 200 and reply['body'].get('reference') == reference, 'owner-baseline-reference')
    ids = [pool['pool_id'] for pool in reply['body']['pools']]
    require(sorted(ids) == sorted(expected), 'owner-baseline-pool-set')


def quote(config, amount, expected):
    request = dict(chainKey=CHAIN, kind='EXACT_IN', sellToken=TOKEN0, buyToken=TOKEN1,
                   sellAmount=amount, slippageBps=50, verification='FAST', constraints={'maxHops': 1})
    reply = read_http(origin(config) + '/v1/quote', config['api']['auth_token'], request, timeout=20)
    body = reply.get('body') or {}
    require(reply['http_status'] == 200, f"quote-status:{reply['http_status']}:{body.get('error')}")
    require(body.get('estimateOnly') is True and body.get('sellAmount') == amount
            and int(body['grossBuyAmount']) > 0, 'quote-amount')
    require(sorted(body['quality']['candidateScope']) == sorted(expected), 'quote-local-pool-set')
    return body['snapshotRef'], reply['body_sha256']


def exercise(binaries, root, stack, infra):
    rpc = endpoint(stack, Chain().provider(False))
    ports = set()
    while len(ports) < 3:
        ports.add(free_port())
    go_port, control_port, router_port = sorted(ports)
    go = config_for('chain-parser-go', root / 'go', secrets.token_urlsafe(32), go_port)
    parser_config(go, infra, 'go')
    go['api'].update(tls=infra.http_tls_fields('go'), state_control_listen=f'127.0.0.1:{control_port}')
    ids = ['0x' + f'{i:02x}' * 20 for i in range(3, 36)]
    pools = [dict(id=pool_id, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                  fee_numerator=3, fee_denominator=1000, program_id='', accounts=[]) for pool_id in ids]
    chain = go['chains'][0]
    chain.update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=[rpc], pools=pools)
    router = config_for('dex-router', root / 'router', secrets.token_urlsafe(32), router_port)
    # The pair already has routes. The one additional known pool is outside
    # the owner's initial 32 and can only arrive through an owner publication.
    router['chains'] = [dict(chain, rpc_urls=[], pools=pools[-1:])]
    router['api']['quote_timeout_ms'] = 15000
    router['routing'].update(max_candidates=64, max_pools_per_hop=64)
    router['control']['min_commit_remaining_ms'] = 8000
    client = infra.http_tls_fields('router')
    router['journal'].update(transport='kafka', request_timeout_ms=8000, source_tls=client,
                             source_urls=[origin(go)], source_auth_tokens={origin(go): go['api']['auth_token']},
                             state_control_sources={origin(go): f'https://localhost:{control_port}'})
    router['journal']['kafka'].update(infra.kafka_fields('router'), transaction_timeout_ms=5000)
    router['journal']['kafka']['topics'] = dict(go['journal']['kafka']['topics'])
    context = tls_context(client)
    owner = stack.enter_context(running(str(binaries['go']), root / 'go', go))
    before = status(owner, go, CHAIN, 'owner-initial', lambda _: True, context=context)
    owner_scope(go, context, before, ids[:-1])
    replica = stack.enter_context(running(str(binaries['router']), root / 'router', router))
    status(replica, router, CHAIN, 'router-initial', lambda ref: ref == before)
    sources = recovery_sources(root / 'router' / 'process.log', [CHAIN], 'OWNER_STATE_CONTROL_AND_KAFKA')
    after, first_hash = quote(router, '10000', ids)
    require(after['online_generation'] == before['online_generation'] + 1
            and after['journal_seq'] == before['journal_seq'] + 1
            and after['scope_hash'] != before['scope_hash'], 'expected-one-scope-publication')
    for field in ('block', 'owner_service', 'owner_assignment_version', 'canonical_epoch', 'writer_epoch'):
        require(after[field] == before[field], f'changed-anchor-or-authority:{field}')
    owner_scope(go, context, after, ids)
    status(replica, router, CHAIN, 'router-expanded', lambda ref: ref == after)
    # Change the amount to force a fresh quote without repeating the expansion.
    repeated, second_hash = quote(router, '11000', ids)
    require(repeated == after, 'second-quote-republished-scope')
    owner_scope(go, context, after, ids)
    return dict(initial_reference=before, expanded_reference=after, requested_pool=ids[-1],
                initial_pools=len(ids) - 1, expanded_pools=len(ids), initial_recovery=sources,
                quote_response_sha256=[first_hash, second_hash])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for role in ('go', 'router', 'output'):
        parser.add_argument(f'--{role}', required=True, type=Path)
    args = parser.parse_args()
    require(not args.output.exists() and not args.output.is_symlink(), 'report-path-must-be-new')
    binaries = {role: getattr(args, role).resolve(strict=True) for role in ('go', 'router')}
    identities = {role: sha256(path.read_bytes()).hexdigest() for role, path in binaries.items()}
    with tempfile.TemporaryDirectory(prefix='xone-quote-scope-') as temp, ExitStack() as stack:
        infra = stack.enter_context(TLSAuthorityFixture(owner_http_tls=True))
        observations = exercise(binaries, Path(temp), stack, infra)
    require(all(sha256(path.read_bytes()).hexdigest() == identities[role] for role, path in binaries.items()),
            'binary-changed-during-quote-scope-acceptance')
    args.output.parent.mkdir(parents=True, exist_ok=True)
    atomic_json(args.output, dict(scope=SCOPE, verdict='PASS', binary_sha256=identities, **observations))
    print(json.dumps(dict(scope=SCOPE, verdict='PASS', initial_pools=32, expanded_pools=33)))


if __name__ == '__main__':
    main()

#!/usr/bin/env python3
"""Verify normal Parser publishers and the Router with private PG/Kafka mTLS."""

import argparse
from contextlib import ExitStack
import copy
from hashlib import sha256
import json
from pathlib import Path
import secrets
import ssl
import subprocess
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.request import HTTPSHandler, HTTPRedirectHandler, ProxyHandler, Request, build_opener

from configuration import config_for, save_config
from parser_field_sampler import atomic_json
from r01_public_catalog_solana_process import archived_live_bank_inputs, free_port, make_configs, read_http
from r01_public_catalog_solana_rebuild import VerificationError, require
from r04_solana_head_first_recovery import RecoveryBankRPC, await_http, running
from r04_verified_recovery_process import stop
from reorg_smoke import Chain, GENESIS, POOL, TOKEN0, TOKEN1
from tls_authority_fixture import TLSAuthorityFixture, private_file


CLIENT_CERT_REJECTIONS = {
    'TLSV13_ALERT_CERTIFICATE_REQUIRED', 'SSLV3_ALERT_BAD_CERTIFICATE', 'SSLV3_ALERT_HANDSHAKE_FAILURE',
}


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
    return process.stdout


def checked_public_hash(result):
    report = json.loads(result)
    digest = report.get('public_hash', '')
    require(report.get('valid') is True and isinstance(digest, str) and len(digest) == 64
            and all(char in '0123456789abcdef' for char in digest), 'router-peer-config-public-hash-missing')
    return digest


def origin(config):
    address = config['api']['listen']
    if config['api'].get('tls'):
        return 'https://localhost:' + address.rsplit(':', 1)[1]
    return 'http://' + address


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


def tls_context(profile, *, client_certificate=True):
    context = ssl.create_default_context(cafile=profile['ca_file'])
    if client_certificate:
        context.load_cert_chain(profile['cert_file'], profile['key_file'])
    return context


def verified_http(url, token, context, *, decode_json=True):
    headers = {'Authorization': 'Bearer ' + token} if token else {}
    request = Request(url, headers=headers)
    opener = build_opener(ProxyHandler({}), HTTPSHandler(context=context), NoRedirect())
    max_bytes = 32 << 20
    try:
        with opener.open(request, timeout=2) as response:
            status_code, content_type, data = response.status, response.headers.get_content_type(), response.read(max_bytes + 1)
    except HTTPError as error:
        with error:
            status_code, content_type, data = error.code, error.headers.get_content_type(), error.read(max_bytes + 1)
    except (URLError, OSError) as error:
        cause = error.reason if isinstance(error, URLError) else error
        return {'http_status': None, 'tls_reason': getattr(cause, 'reason', None),
                'certificate_verify_code': getattr(cause, 'verify_code', None)}
    require(len(data) <= max_bytes, 'owner-http-response-budget')
    return {'http_status': status_code, 'content_type': content_type,
            'body': json.loads(data) if decode_json and content_type == 'application/json' else {},
            'body_sha256': sha256(data).hexdigest(), 'body_size': len(data)}


def status(process, config, chain, label, matches, *, context=None):
    token = config['api']['auth_token']
    url = f'{origin(config)}/internal/chains/{chain}/status'

    def ready(response):
        body = response.get('body') or {}
        ref = body.get('snapshot_ref')
        return response['http_status'] == 200 and body.get('ready') is True and ref and matches(ref)

    def probe():
        return verified_http(url, token, context) if context else read_http(url, token, timeout=1)

    body = await_http(process, probe, ready, time.monotonic() + 35, label)
    return body['snapshot_ref']


def verify_owner_http(config, chain, context, ca_only, expected):
    endpoint = f'{origin(config)}/internal/chains/{chain}'
    token = config['api']['auth_token']
    landing = endpoint + '/status'
    no_cert = verified_http(landing, token, ca_only)
    require(no_cert['http_status'] is None and no_cert['tls_reason'] in CLIENT_CERT_REJECTIONS,
            f'{chain}:missing-client-cert-not-rejected-during-TLS:{no_cert["http_status"]}:{no_cert.get("tls_reason")}')
    wrong_host = verified_http(landing.replace('://localhost:', '://127.0.0.1:'), token, context)
    require(wrong_host['http_status'] is None and wrong_host['certificate_verify_code'] in (62, 64),
            f'{chain}:wrong-owner-hostname-not-rejected')
    no_token = verified_http(landing, None, context)
    require(no_token['http_status'] == 401 and no_token['body'].get('error') == 'UNAUTHORIZED',
            f'{chain}:missing-bearer-not-rejected')
    allowed = verified_http(landing, token, context)
    require(allowed['http_status'] == 200 and allowed['body'].get('ready') is True
            and allowed['body'].get('snapshot_ref') == expected, f'{chain}:authorized-owner-ref')
    bootstrap = verified_http(endpoint + '/bootstrap', token, context, decode_json=False)
    require(bootstrap['http_status'] == 200 and bootstrap['content_type'] in ('application/octet-stream', 'application/x-protobuf')
            and bootstrap['body_size'] > 0, f'{chain}:authorized-owner-bootstrap')
    return dict(no_client_certificate_alert=no_cert['tls_reason'], wrong_hostname_verify_code=wrong_host['certificate_verify_code'],
                no_bearer_http_status=no_token['http_status'], authorized_http_status=allowed['http_status'],
                bootstrap_http_status=bootstrap['http_status'], bootstrap_sha256=bootstrap['body_sha256'])


def recovery_sources(path, chains, recovery_source):
    expected = set(chains)
    sources = {}
    deadline = time.monotonic() + 4
    with path.open() as log:
        while time.monotonic() < deadline:
            line = log.readline()
            if not line:
                time.sleep(0.05)
                continue
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if isinstance(event, dict) and event.get('event') == 'quote_scope_restored':
                fields = event['fields']
                if fields.get('source') == recovery_source and fields.get('chain_key') in expected:
                    sources[fields['chain_key']] = fields['source']
                    if sources.keys() == expected:
                        return sources
    require(False, f'router-did-not-recover-both-chains-via:{recovery_source}')


def recovery_failure_codes(path, event):
    with path.open('rb') as stream:
        stream.seek(max(0, path.stat().st_size - 65_536))
        failures = set()
        for line in stream.read().splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if isinstance(row, dict) and row.get('event') == event:
                fields = row['fields']
                failures.add((fields.get('chain_key', ''), fields.get('error_code', '')))
    return sorted(failures)


def peer_checkpoint_route(base, chain):
    return f'{base}/internal/chains/{chain}/peer-checkpoint'


def verify_peer_http(config, peer_url, client, ca_only, chain, expected, owner_tokens):
    token = config['api']['checkpoint_peer']['auth_token']
    route = peer_checkpoint_route(peer_url, chain)
    no_cert = verified_http(route, token, ca_only)
    require(no_cert['http_status'] is None and no_cert['tls_reason'] in CLIENT_CERT_REJECTIONS,
            f'{chain}:peer-missing-cert-not-rejected:{no_cert.get("tls_reason")}')
    wrong_host = verified_http(route.replace('://localhost:', '://127.0.0.1:'), token, client)
    require(wrong_host['http_status'] is None and wrong_host['certificate_verify_code'] in (62, 64),
            f'{chain}:peer-wrong-server-name-not-rejected')
    public_token = config['api']['auth_token']
    rejected = {}
    for role, wrong_token in {'missing': None, 'public_router': public_token, **owner_tokens}.items():
        result = verified_http(route, wrong_token, client)
        require(result['http_status'] == 401 and result['body'].get('error') == 'UNAUTHORIZED',
                f'{chain}:peer-{role}-bearer-was-not-rejected')
        rejected[role] = result['http_status']
    public_route = peer_checkpoint_route(origin(config), chain)
    for role, wrong_token in (('public_router', public_token), ('peer', token)):
        require(verified_http(public_route, wrong_token, None)['http_status'] == 404,
                f'{chain}:peer-route-on-public-router:{role}')
    accepted = verified_http(route, token, client)
    require(accepted['http_status'] == 200 and accepted['body'].get('reference') == expected,
            f'{chain}:peer-checkpoint-reference-mismatch')
    cursor = accepted['body'].get('cursor', {})
    require(cursor.get('topic') == config['journal']['kafka']['topics'][chain] and cursor.get('partition') == 0
            and type(cursor.get('offset')) is int and cursor['offset'] > 0, f'{chain}:peer-checkpoint-cursor-invalid')
    return dict(no_client_certificate_alert=no_cert['tls_reason'], wrong_hostname_verify_code=wrong_host['certificate_verify_code'],
                rejected_bearer_http_status=rejected, public_endpoint_http_status=404, authorized_http_status=200,
                cursor=cursor, reference=expected)


def peer_listener_config_checks(binary, root, config, checked):
    original_hash = checked_public_hash(checked)
    rotated = copy.deepcopy(config)
    rotated['api']['checkpoint_peer']['auth_token'] = secrets.token_urlsafe(32)
    rotated_hash = checked_public_hash(check_config(binary, root / 'router-peer-listener-rotated-token', rotated, None))
    require(original_hash == rotated_hash, 'router-peer-listener-token-rotation-changed-public-hash')
    return dict(public_hash=original_hash, rotated_token_public_hash=rotated_hash)


def peer_follower_config_checks(binary, root, config, peer_url):
    original_hash = checked_public_hash(check_config(binary, root / 'router-peer-follower-valid', config, None))
    missing_tls = copy.deepcopy(config)
    journal = missing_tls['journal']
    del journal['checkpoint_peer_tls']
    journal['source_auth_tokens'][peer_url] = journal.pop('checkpoint_peer_auth_tokens')[peer_url]
    check_config(binary, root / 'router-peer-follower-missing-tls', missing_tls, 'CHECKPOINT_PEER_CONFIG_INVALID')
    rotated = copy.deepcopy(config)
    rotated['journal']['checkpoint_peer_auth_tokens'][peer_url] = secrets.token_urlsafe(32)
    rotated_hash = checked_public_hash(check_config(binary, root / 'router-peer-follower-rotated-token', rotated, None))
    require(original_hash == rotated_hash, 'router-peer-outbound-token-rotation-changed-public-hash')
    return dict(follower_public_hash=original_hash, outbound_token_rotation_public_hash=rotated_hash,
                missing_peer_tls_config_error='CHECKPOINT_PEER_CONFIG_INVALID')


def recover_from_peer(binary, root, stack, publisher, config, infra, chains, initial, owner_tokens):
    peer = config['api']['checkpoint_peer']
    peer_url = 'https://localhost:' + peer['listen'].rsplit(':', 1)[1]
    profile = infra.peer_tls_fields('client')
    client, ca_only = tls_context(profile), tls_context(profile, client_certificate=False)
    wire = {chain: verify_peer_http(config, peer_url, client, ca_only, chain, initial[role], owner_tokens)
            for role, chain in chains.items()}
    follower = copy.deepcopy(config)
    follower['state']['path'] = str(root / 'router-peer-follower-state')
    follower['api'].update(listen=f'127.0.0.1:{free_port()}', auth_token=secrets.token_urlsafe(32))
    follower['api'].pop('checkpoint_peer')
    follower['control']['instance_id'] = 'router-peer-follower'
    follower['logging']['level'] = 'debug'
    journal = follower['journal']
    for key in ('source_tls', 'state_control_sources', 'checkpoint_store'):
        journal.pop(key, None)
    journal.update(source_urls=[], source_auth_tokens={}, checkpoint_peer_urls=[peer_url], checkpoint_peer_tls=profile,
                   checkpoint_peer_auth_tokens={peer_url: peer['auth_token']})
    journal['kafka']['replica_id'] = 'router-peer-follower'
    config_checks = peer_follower_config_checks(binary, root, follower, peer_url)
    directory = root / 'router-peer-follower'
    process = stack.enter_context(running(str(binary), directory, follower))
    log = directory / 'process.log'
    try:
        for role, chain in chains.items():
            status(process, follower, chain, f'{role}-peer-router-initial', lambda ref: ref == initial[role])
    except VerificationError as error:
        raise VerificationError(f'{error}:router-peer-recovery-codes:'
                                f'{recovery_failure_codes(log, "peer_checkpoint_unavailable")}') from error
    recovered = recovery_sources(log, chains.values(), 'PEER_CHECKPOINT_AND_KAFKA')
    stop(publisher)
    require(publisher.poll() is not None, 'peer-router-publisher-did-not-stop')
    for chain in chains.values():
        require(verified_http(peer_checkpoint_route(peer_url, chain), peer['auth_token'], client)['http_status'] is None,
                f'{chain}:peer-publisher-reachable-after-stop')
    return process, follower, dict(checkpoints=wire, cold_recovery=recovered, owner_source_count=0,
                                   publisher_stopped_before_kafka_follow=True, **config_checks)


def verify_state_control(binary, workdir, config, client, control_origin, expected):
    chain = config['chains'][0]
    chain_key = chain['key']
    require(len(chain['pools']) == 1, f'{chain_key}:probe-expects-one-pool')
    topic = config['journal']['kafka']['topics'][chain_key]
    with tempfile.TemporaryDirectory(prefix='state-control-probe-', dir=workdir) as temp:
        request_path = private_file(Path(temp) / 'input.json', json.dumps({
            'owner_origin': origin(config), 'control_origin': control_origin,
            'token': config['api']['auth_token'], 'tls': client, 'pool_id': chain['pools'][0]['id'],
            'topic': topic, 'reference': expected,
        }))
        with tempfile.TemporaryFile() as recorded:
            result = subprocess.run([binary, '--input', request_path], stdout=recorded,
                                    stderr=subprocess.STDOUT, timeout=30)
            recorded.seek(0)
            raw = recorded.read((64 << 10) + 1)
    require(len(raw) <= 64 << 10, f'{chain_key}:state-control-probe-report-size')
    require(result.returncode == 0, f'{chain_key}:state-control-probe:{raw.decode(errors="replace")[:300]}')
    report = json.loads(raw)
    require(report.get('scope') == 'LOCAL_CONTROLLED_STATE_CONTROL_PROBE' and report.get('reference') == expected
            and report.get('cursor', {}).get('topic') == topic, f'{chain_key}:state-control-probe-report-context')
    return report


def exercise(binaries, root, stack, inputs, infra, *, owner_http_mtls=False, state_control_probe=None,
             router_peer_mtls=False):
    evm = Chain()
    bank = RecoveryBankRPC('cpmm', **inputs)
    bank.advance(1)
    evm_rpc = endpoint(stack, evm.provider(False))
    bank_rpc = endpoint(stack, bank.serve())
    go_token = secrets.token_urlsafe(32)
    rust_token = secrets.token_urlsafe(32) if owner_http_mtls else go_token
    go = config_for('chain-parser-go', root / 'go', go_token, free_port())
    go['chains'][0].update(genesis_hash=GENESIS, confirmation_tag='finalized', rpc_urls=[evm_rpc],
                           pools=[dict(id=POOL, protocol='uniswap-v2', token0=TOKEN0, token1=TOKEN1,
                                       fee_numerator=3, fee_denominator=1000, program_id='', accounts=[])])
    configs = make_configs(bank, root, bank_rpc, free_port(), free_port(), rust_token)
    rust, router = configs['parser'], configs['router']
    parser_config(go, infra, 'go')
    parser_config(rust, infra, 'rust')
    router['chains'].append(dict(copy.deepcopy(go['chains'][0]), rpc_urls=[], pools=[]))
    router['journal'].update(transport='kafka', request_timeout_ms=8000)
    context = ca_only = None
    if owner_http_mtls:
        go['api']['tls'] = infra.http_tls_fields('go')
        rust['api']['tls'] = infra.http_tls_fields('rust')
        router['api']['auth_token'] = secrets.token_urlsafe(32)
        client = infra.http_tls_fields('router')
        router['journal']['source_tls'] = client
        context, ca_only = tls_context(client), tls_context(client, client_certificate=False)
    if router_peer_mtls:
        router['api']['checkpoint_peer'] = dict(listen=f'127.0.0.1:{free_port()}', tls=infra.peer_tls_fields('server'),
                                               auth_token=secrets.token_urlsafe(32))
    sources = {origin(rust): rust_token, origin(go): go_token}
    router['journal'].update(source_urls=list(sources), source_auth_tokens=sources)
    control_sources = {}
    if state_control_probe:
        for config in (go, rust):
            listen_port = free_port()
            config['api']['state_control_listen'] = f'127.0.0.1:{listen_port}'
            control_sources[origin(config)] = f'https://localhost:{listen_port}'
        router['journal']['state_control_sources'] = control_sources
        router['logging']['level'] = 'debug'
    router['journal']['kafka'].update(infra.kafka_fields('router'), transaction_timeout_ms=5000)
    router['control']['min_commit_remaining_ms'] = 8000
    evm_chain = go['chains'][0]['key']
    solana_chain = rust['chains'][0]['key']
    profiles = {'go': go, 'rust': rust, 'router': router}
    evidence = {}
    for role, config in profiles.items():
        checked = check_config(binaries[role], root / f'{role}-valid', config, None)
        if router_peer_mtls and role == 'router':
            evidence['router_peer_listener_config'] = peer_listener_config_checks(binaries[role], root, config, checked)
        mixed = copy.deepcopy(config)
        mixed['journal']['kafka']['allow_plaintext_development'] = True
        check_config(binaries[role], root / f'{role}-mixed', mixed, 'CONFIG_CONSTRAINT_VIOLATION')
        if role in ('go', 'rust'):
            mixed_pg = copy.deepcopy(config)
            mixed_pg['control']['allow_plaintext_development'] = True
            expected = {'go': 'CONTROL_PLAINTEXT_PROFILE', 'rust': 'CONTROL_EXPLICIT_DEVELOPMENT_DSN_REQUIRED'}
            check_config(binaries[role], root / f'{role}-mixed-pg', mixed_pg, expected[role])
    if owner_http_mtls:
        downgraded = copy.deepcopy(router)
        downgraded['journal'].pop('state_control_sources', None)
        source = downgraded['journal']['source_urls'][0]
        plaintext = source.replace('https://', 'http://', 1)
        downgraded['journal']['source_urls'][0] = plaintext
        downgraded['journal']['source_auth_tokens'][plaintext] = sources[source]
        check_config(binaries['router'], root / 'router-plaintext-owner', downgraded,
                     'STATE_SOURCE_TLS_CONFIG_INVALID')
        without_token = copy.deepcopy(router)
        without_token['journal'].pop('state_control_sources', None)
        del without_token['journal']['source_auth_tokens'][source]
        check_config(binaries['router'], root / 'router-no-owner-token', without_token,
                     'STATE_SOURCE_TLS_CONFIG_INVALID')

    owners = {role: stack.enter_context(running(str(binaries[role]), root / role, profiles[role]))
              for role in ('go', 'rust')}
    chains = {'go': evm_chain, 'rust': solana_chain}
    initial = {role: status(owners[role], profiles[role], chain, f'{role}-owner-initial', lambda _: True, context=context)
               for role, chain in chains.items()}
    if owner_http_mtls:
        evidence['owner_https'] = {role: verify_owner_http(profiles[role], chain, context, ca_only, initial[role])
                                   for role, chain in chains.items()}
    if state_control_probe:
        evidence['state_control'] = {
            role: verify_state_control(state_control_probe, root, profiles[role], client,
                                       control_sources[origin(profiles[role])], initial[role])
            for role in chains
        }
    replica = stack.enter_context(running(str(binaries['router']), root / 'router', router))
    try:
        for role, chain in chains.items():
            status(replica, router, chain, f'{role}-router-initial', lambda ref: ref == initial[role])
    except VerificationError as error:
        if state_control_probe:
            log = root / 'router' / 'process.log'
            failures = recovery_failure_codes(log, 'kafka_restore_source_unavailable')
            raise VerificationError(f'{error}:router-recovery-codes:{failures}') from error
        raise
    if owner_http_mtls:
        recovery = 'OWNER_STATE_CONTROL_AND_KAFKA' if state_control_probe else 'OWNER_CHECKPOINT_AND_KAFKA'
        evidence['router_initial_recovery'] = recovery_sources(root / 'router' / 'process.log', chains.values(), recovery)
    if router_peer_mtls:
        replica, router, evidence['router_peer'] = recover_from_peer(
            binaries['router'], root, stack, replica, router, infra, chains, initial,
            {'go_owner': go_token, 'rust_owner': rust_token},
        )

    evm.head += 2
    bank.advance(1)
    anchor = {'go': (evm.head, evm.block(evm.head)['hash']), 'rust': (bank.slot, bank.block['blockhash'])}
    current = {}
    for role, chain in chains.items():
        def matches(ref):
            block = ref['block']
            return (block['number_or_slot'], block['hash']) == anchor[role] and ref['journal_seq'] > initial[role]['journal_seq']

        current[role] = status(owners[role], profiles[role], chain, f'{role}-owner-advanced', matches, context=context)
        status(replica, router, chain, f'{role}-router-advanced', lambda ref: ref == current[role])
    return {'initial': initial, 'advanced': current, **evidence}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for role in ('go', 'rust', 'router'):
        parser.add_argument(f'--{role}', required=True, type=Path)
    parser.add_argument('--output', required=True, type=Path)
    parser.add_argument('--owner-http-mtls', action='store_true', help='also exercise Parser HTTPS and Router client authentication')
    parser.add_argument('--state-control-probe', type=Path, help='add actual StateControl gRPC checks in owner HTTPS mode')
    parser.add_argument('--router-peer-mtls', action='store_true', help='verify cold Router restore from a private mutual-TLS peer')
    args = parser.parse_args()
    if args.state_control_probe and not args.owner_http_mtls:
        parser.error('--state-control-probe requires --owner-http-mtls')
    if args.router_peer_mtls and not args.owner_http_mtls:
        parser.error('--router-peer-mtls requires --owner-http-mtls')
    if args.owner_http_mtls:
        require(not args.output.exists() and not args.output.is_symlink(), 'owner-http-report-path-must-be-new')
    binaries = {role: getattr(args, role).resolve(strict=True) for role in ('go', 'rust', 'router')}
    probe = args.state_control_probe.resolve(strict=True) if args.state_control_probe else None
    if probe:
        binaries['state_control_probe'] = probe
    identities = {role: sha256(path.read_bytes()).hexdigest() for role, path in binaries.items()}
    with tempfile.TemporaryDirectory(prefix='xone-parser-tls-process-') as temp, ExitStack() as stack:
        infra = stack.enter_context(TLSAuthorityFixture(owner_http_tls=args.owner_http_mtls, router_peer_tls=args.router_peer_mtls))
        inputs = stack.enter_context(archived_live_bank_inputs())
        observations = exercise(binaries, Path(temp), stack, inputs, infra, owner_http_mtls=args.owner_http_mtls,
                                state_control_probe=probe, router_peer_mtls=args.router_peer_mtls)
    require(all(sha256(path.read_bytes()).hexdigest() == identities[role] for role, path in binaries.items()),
            'binary-changed-during-transport-acceptance')
    args.output.parent.mkdir(parents=True, exist_ok=True)
    if args.router_peer_mtls:
        scope = 'LOCAL_CONTROLLED_ROUTER_PEER_MTLS'
    elif probe:
        scope = 'LOCAL_CONTROLLED_STATE_CONTROL_MTLS'
    else:
        scope = 'LOCAL_CONTROLLED_OWNER_HTTP_MTLS' if args.owner_http_mtls else 'LOCAL_CONTROLLED_MTLS'
    atomic_json(args.output, {'scope': scope, 'verdict': 'PASS',
                              'binary_sha256': identities, **observations})
    print(json.dumps({'verdict': 'PASS', 'scope': scope, 'roles': ['go', 'router', 'rust']}))


if __name__ == '__main__':
    main()

"""Start an isolated Agave ledger and keep its native Bank exporter live across owner restarts."""
from contextlib import contextmanager
from http.client import HTTPConnection, HTTPException
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import time

from configuration import config_for
from infrastructure import port
from r01_public_catalog_solana_rebuild import VerificationError, canonical_json_digest, digest, require


CHAIN = 'solana:localnet'
# live_validator::native_validator_publishes_three_protocol_quotes. Ledger-specific
# endpoints, genesis and absolute paths change on every new validator boot.
TEMPLATE_SHA256 = '56b21f5e5fc94e902526a804144b287c3241815175b643887be8579024f2ad70'


def _template(template, directory):
    config = json.loads((template / 'parser-config.json').read_bytes())
    chain, = config['chains']
    source = config['yellowstone'][CHAIN]
    chain.update(genesis_hash='', rpc_urls=[])
    for key in ('catalog_file', 'manifest_directory', 'endpoint'):
        del source[key]
    accounts = {path.stem: path.read_bytes() for path in (template / 'accounts').glob('*.json')}
    identity = dict(accounts={key: digest(data) for key, data in accounts.items()}, chain=chain, source=source)
    require(canonical_json_digest(identity) == TEMPLATE_SHA256, 'native cold validator template changed')
    (directory / 'accounts').mkdir()
    for key, data in accounts.items():
        (directory / 'accounts' / (key + '.json')).write_bytes(data)
    return chain, source


def _genesis(process, rpc, log):
    deadline = time.monotonic() + 60
    while time.monotonic() < deadline:
        require(process.poll() is None, f'validator exited before genesis RPC, inspect {log}')
        client = HTTPConnection('127.0.0.1', rpc, timeout=3)
        try:
            client.request('POST', '/', json.dumps(dict(jsonrpc='2.0', id=1, method='getGenesisHash', params=[])),
                           {'Content-Type': 'application/json'})
            response = client.getresponse()
            if response.status == 200:
                value = json.loads(response.read(4096))
                require(value.get('id') == 1 and isinstance(value.get('result'), str)
                        and value['result'], 'invalid local genesis response')
                return value['result']
        except (OSError, HTTPException):
            # The validator starts its RPC listener after opening the ledger.
            pass
        finally:
            client.close()
        time.sleep(.1)
    raise VerificationError(f'validator genesis RPC timed out, inspect {log}')


@contextmanager
def _start(directory, binary, rpc, faucet=0):
    args = [binary, '--ledger', directory / 'ledger', '--account-dir', directory / 'accounts',
            '--bind-address', '127.0.0.1', '--gossip-port', '0', '--rpc-port', str(rpc),
            '--faucet-port', str(faucet), '--ticks-per-slot', '64']
    env = os.environ.copy()
    env.pop('XONE_BANK_SOURCE_CONFIG', None)
    if faucet:
        args.extend(['--geyser-plugin-config', directory / 'geyser.json'])
        env['XONE_BANK_SOURCE_CONFIG'] = str(directory / 'native-source.json')
    log = directory / ('geyser.log' if faucet else 'genesis.log')
    with log.open('xb') as stream, subprocess.Popen(args, env=env, stdout=stream, stderr=stream) as process:
        try:
            yield process, _genesis(process, rpc, log)
            require(process.poll() is None, f'validator exited during recovery, inspect {log}')
        finally:
            process.kill()
            process.wait(timeout=15)


@contextmanager
def validator(root: Path, template: Path, binary: Path, plugin: Path):
    directory = root.resolve(strict=True) / 'validator'
    directory.mkdir(mode=0o700)
    chain, source = _template(template, directory)
    manifests = directory / 'manifests'
    manifests.mkdir()
    # Reserve the exporter and faucet sockets while selecting an RPC port.
    with socket.socket() as grpc_sock, socket.socket() as faucet_sock:
        grpc_sock.bind(('127.0.0.1', 0))
        faucet_sock.bind(('127.0.0.1', 0))
        grpc = '127.0.0.1:' + str(grpc_sock.getsockname()[1])
        faucet = faucet_sock.getsockname()[1]
        rpc = port()
        with _start(directory, binary, rpc) as (_, genesis):
            rpc_url = f'http://127.0.0.1:{rpc}'
            chain.update(genesis_hash=genesis, rpc_urls=[rpc_url])
    catalog = directory / 'catalog.json'
    catalog.write_text(json.dumps(dict(version=1, revision=1, chain_key=CHAIN, genesis_hash=genesis,
                                       pools=chain['pools'])))
    paths = dict(catalog_file=str(catalog), manifest_directory=str(manifests))
    source.update(paths, endpoint='http://' + grpc)
    (directory / 'native-source.json').write_text(json.dumps(dict(
        **paths, chain_key=CHAIN, genesis_hash=genesis, source_id=source['source_id'], max_bytes=33554432,
        max_updates=65536, max_banks=256, max_sessions=4)))
    (directory / 'geyser.json').write_text(json.dumps(dict(
        libpath=str(plugin.resolve(strict=True)), tokio=dict(worker_threads=2),
        grpc=dict(listen=[dict(address=grpc)], replay_stored_slots=192))))
    with _start(directory, binary, rpc, faucet) as (process, actual):
        require(actual == genesis, 'validator genesis changed after enabling native Bank export')
        (directory / 'inputs.json').write_text(json.dumps(dict(
            genesis_hash=genesis, template_sha256=TEMPLATE_SHA256, rpc_url=rpc_url, grpc=grpc,
            validator_pid=process.pid)))
        config = config_for('chain-parser-rust', directory, secrets.token_urlsafe(32), port())
        config.update(chains=[chain], yellowstone={CHAIN: source})
        config['startup']['max_baseline_age_ms'] = 180000
        yield config

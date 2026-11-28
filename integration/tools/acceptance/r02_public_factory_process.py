#!/usr/bin/env python3
"""Follow a fixed public Ethereum factory event through the Go owner and Router."""

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

from configuration import ROOT, config_for, save_config, service_command
from r01_public_catalog import require
from r01_public_catalog_evm_process import free_port, read_http


CHAIN = 'evm:1'
GENESIS = '0xd4e56740f876aef8c010b86a40d5f56745a118d0906a34e69aec8c0db1cb8fa3'
HEIGHT = 26514620
BLOCK = '0x04862a175c97cf287915662452bacdc65635853bceaeb9099ba07038db712ea3'
FACTORY = '0x5c69bee701ef814a2b6a3edd4b1652cb9cc5aa6f'
FACTORY_CODE = '3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321'
PAIR_CODE = '8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4'
STATIC_PAIR = '0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc'
NEW_PAIR = '0x92f84ee111ea999a88655f77843ba36534dfecca'
WETH = '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2'
USDC = '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48'
NEW_TOKEN = '0x2773102456a7ba64da984646ed3b0e871b84dcb8'
SOURCES = ('https://ethereum-rpc.publicnode.com', 'https://eth.drpc.org')


def proxy(stack, source, advanced):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def do_POST(self):
            size = int(self.headers.get('Content-Length', '0'))
            if not 0 < size <= 1 << 20:
                self.send_error(400)
                return
            query = json.loads(self.rfile.read(size))
            requests = query if isinstance(query, list) else [query]
            height = HEIGHT if advanced.is_set() else HEIGHT - 1
            for request in requests:
                if (request['method'] == 'eth_getBlockByNumber'
                        and request['params'][0] in ('latest', 'safe', 'finalized')):
                    request['params'][0] = hex(height)
            if len(requests) == 1 and requests[0]['method'] == 'eth_blockNumber':
                payload = json.dumps(dict(jsonrpc='2.0', id=requests[0]['id'], result=hex(height))).encode()
                status = 200
            else:
                upstream = subprocess.run(
                    ['curl', '-sS', '--max-time', '9', '--max-filesize', str(16 << 20),
                     '-H', 'content-type: application/json', '--data-binary', '@-', '--write-out', '%{http_code}', source],
                    input=json.dumps(query).encode(), capture_output=True,
                )
                if upstream.returncode:
                    self.send_error(502)
                    return
                payload, status = upstream.stdout[:-3], int(upstream.stdout[-3:])
            self.send_response(status)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    server = stack.enter_context(ThreadingHTTPServer(('127.0.0.1', 0), Handler))
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    stack.callback(server.shutdown)
    return f'http://127.0.0.1:{server.server_port}'


def start(stack, service, config, directory, binary):
    path = save_config(directory, config)
    command = [str(binary), '--config', str(path)] if binary else service_command(service, path)
    log = stack.enter_context((directory / 'service.log').open('w'))
    child = subprocess.Popen(command, cwd=ROOT / service, stdout=log, stderr=subprocess.STDOUT)

    def stop():
        if child.poll() is None:
            child.terminate()
            try:
                child.wait(timeout=12)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()

    stack.callback(stop)
    return child


def wait(child, url, token, predicate, timeout=150):
    deadline = time.monotonic() + timeout
    while True:
        response = read_http(url, token)
        body = response.get('body', {})
        if response['status'] == 200 and predicate(body):
            return body
        if child.poll() is not None or time.monotonic() >= deadline:
            raise RuntimeError(f'{url}: {str(response)[:1800]}')
        time.sleep(.6)


def ensure_scope(url, token, generation):
    request = urllib.request.Request(
        url, data=json.dumps(dict(pool_ids=[STATIC_PAIR, NEW_PAIR], expected_online_generation=generation)).encode(),
        headers={'Authorization': 'Bearer ' + token, 'Content-Type': 'application/json'},
    )
    deadline = time.monotonic() + 90
    while True:
        try:
            with urllib.request.urlopen(request, timeout=65) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            if error.code != 429 or time.monotonic() >= deadline:
                raise
        time.sleep(.4)


def quote(router, token, sell, buy, amount, expected):
    body = dict(chainKey=CHAIN, kind='EXACT_IN', sellToken=sell, buyToken=buy, sellAmount=amount,
                slippageBps=50, verification='FAST', constraints=dict(maxHops=1))
    response = read_http(router + '/v1/quote', token, body)
    require(response['status'] == 200, f'FACTORY_QUOTE_FAILED: {str(response)[:500]}')
    result = response['body']
    routes = result['routes']
    require(result['estimateOnly'] and len(routes) == 1
            and [edge['pool_id'] for edge in routes[0]['path']['edges']] == [NEW_PAIR]
            and result['grossBuyAmount'] == expected, 'FACTORY_QUOTE_NOT_BOUND_TO_NEW_PAIR')
    return result


def run(out, parser_binary, router_binary):
    token = secrets.token_urlsafe(32)
    advanced = threading.Event()
    parser_port, router_port = free_port(), free_port()
    parser, router = f'http://127.0.0.1:{parser_port}', f'http://127.0.0.1:{router_port}'
    prefix = f'{parser}/internal/chains/{CHAIN}'
    source_status = prefix + '/source-status'
    base = dict(key=CHAIN, owner_service='chain-parser-go', assignment_version=1,
                genesis_hash=GENESIS, confirmation_tag='finalized', auto_reorg_window=8)
    with ExitStack() as stack:
        readers = [proxy(stack, endpoint, advanced) for endpoint in SOURCES]
        parser_cfg = config_for('chain-parser-go', out / 'parser', token, parser_port)
        parser_cfg['history']['enabled'] = False
        parser_cfg['startup']['max_tail_blocks'] = 8
        parser_cfg['journal'].update(
            poll_interval_ms=4000, request_timeout_ms=60000,
            raw_evidence=dict(max_bytes=256 << 20, max_records=5000, max_record_bytes=80 << 20),
        )
        parser_cfg['chains'] = [dict(
            base, rpc_urls=readers, block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
            native_proof=dict(max_bytes=64 << 20, max_headers=64, max_window_blocks=16,
                              max_transactions=4096, max_lookahead=32),
            provider_probe=dict(
                historical_height=26514149,
                historical_hash='0xa87c1ec701ce3caf851477f98f1a1192aea5fc18ef6e56ad34a1e8902be94b80',
                account='0x1111111111111111111111111111111111111111', timeout_ms=30000, interval_ms=20000,
                max_backoff_ms=30000, max_age_ms=120000, max_providers=2,
            ),
            dynamic_catalog=dict(
                timeout_ms=45000, max_candidates=16, max_pools=16, max_bytes=16 << 20,
                max_receipts=4096, max_logs=10000,
                sources=[dict(address=FACTORY, version='uniswap-v2', provenance_id='uniswap-v2-ethereum-original',
                              factory_code_sha256=FACTORY_CODE, pool_code_sha256=PAIR_CODE, since=0)],
            ),
            pools=[dict(id=STATIC_PAIR, protocol='uniswap-v2', token0=USDC, token1=WETH, fee_numerator=3,
                        fee_denominator=1000, v2=dict(expected_factory=FACTORY, expected_code_sha256=PAIR_CODE))],
        )]
        owner = start(stack, 'chain-parser-go', parser_cfg, out / 'parser', parser_binary)
        initial = wait(owner, source_status, token, lambda state:
                       state.get('discovery', {}).get('baseline_boundary_height') == HEIGHT - 1)
        require(initial['catalog']['pool_count'] == 0, 'FACTORY_POOL_ALREADY_ADMITTED')
        scope_url = prefix + '/ensure-pool-scope'
        absent = read_http(scope_url, token, dict(pool_ids=[NEW_PAIR], expected_online_generation=1))
        require(absent['status'] == 404 and absent['body']['error'] == 'POOL_NOT_IN_ADMITTED_CATALOG',
                'FACTORY_POOL_ACCEPTED_BEFORE_CREATION')
        advanced.set()
        admitted = wait(owner, source_status, token, lambda state:
                        state.get('catalog', {}).get('ready')
                        and state['catalog']['pool_count'] == 1
                        and state.get('discovery', {}).get('covered_height') == HEIGHT)
        cursor = admitted['discovery']
        require(admitted['catalog']['anchor']['Hash'] == BLOCK
                and cursor['discovery_journal_seq'] == cursor['online_journal_seq']
                and cursor['pending_owner_records'] == cursor['queued_complete_blocks'] == 0,
                'FACTORY_ADMISSION_NOT_BOUND_TO_OWNER_COMMIT')
        generation = admitted['catalog']['fence']['Generation']
        scope = ensure_scope(scope_url, token, generation)
        ref = scope['snapshot_ref']
        require(scope['ready'] and set(scope['pool_ids']) == {STATIC_PAIR, NEW_PAIR}
                and ref['block']['hash'] == BLOCK and ref['online_generation'] == generation + 1,
                'FACTORY_SCOPE_MISSING_COMMITTED_POOL')

        router_cfg = config_for('dex-router', out / 'router', token, router_port)
        router_cfg['chains'] = [dict(base, rpc_urls=[], pools=[])]
        router_cfg['journal'].update(source_urls=[parser], source_auth_tokens={parser: token})
        quote_process = start(stack, 'dex-router', router_cfg, out / 'router', router_binary)
        options = wait(quote_process, router + '/v1/quote-options', token, lambda state: any(
            chain['ready'] and {pool['poolId'] for pool in chain['pools'] if pool['available']} == {STATIC_PAIR, NEW_PAIR}
            for chain in state.get('chains', []) if chain['chainKey'] == CHAIN
        ), timeout=40)
        forward = quote(router, token, WETH, NEW_TOKEN, '1000000000000000', '446424573501097031298974611')
        reverse = quote(router, token, NEW_TOKEN, WETH, forward['grossBuyAmount'], '984211133872795')
        require(forward['snapshotRef'] == reverse['snapshotRef'], 'FACTORY_QUOTE_SNAPSHOT_CHANGED')
        report = dict(initial=initial, absent=absent, admission=admitted, scope=scope, quote_options=options,
                      forward=forward, reverse=reverse, authority='fixed public RPC, local HTTP journal')
        (out / 'report.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument('--parser-bin', type=Path)
    args.add_argument('--router-bin', type=Path)
    opts = args.parse_args()
    output = Path(tempfile.mkdtemp(prefix='xone-r02-public-factory-'))
    print(f'Acceptance evidence: {output}', flush=True)
    run(output, opts.parser_bin and opts.parser_bin.resolve(), opts.router_bin and opts.router_bin.resolve())
    print(f'Passed: {output / "report.json"}')

#!/usr/bin/env python3
"""Normal binaries with local PG/Kafka, controlled height gaps and retention loss.

The default suite advances synthetic heights. The single-pool scenarios
exercise measured downtime, owner takeover, or cold quote recovery from a peer.
"""
from pathlib import Path
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import argparse
from contextlib import contextmanager
import hashlib
import json
import re
import secrets
import shutil
import signal
import subprocess
import tempfile
import threading
import time
import urllib.request

from infrastructure import Infrastructure, ROOT, port
from configuration import config_for, save_config, service_command
from joint_quote_window import NoRedirect
from smoke import http, wait_scope
from kafka_smoke import wait
from weighted_evidence import source_hash, write_result

OUT = ROOT/'integration/artifacts/local'
TARGET = OUT/'r01-r04-recovery-normal-process.json'
BINARIES = ['chain-parser-go/bin/chain-parser-go', 'dex-router/target/debug/dex-router']
TOPIC = 'canonical.evm-31337.v1'
PEER_MAINTENANCE_INTERVAL_MS = 180000
PEER_OWNER_POLL_MS = 5000
GENESIS = '0x' + '99' * 32
EMPTY_RECEIPTS_ROOT = '0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421'
RETENTION_POOL = {
    'id': '0x' + '03' * 20,
    'protocol': 'uniswap-v2',
    'token0': '0x' + '01' * 20,
    'token1': '0x' + '02' * 20,
    'fee_numerator': 3,
    'fee_denominator': 1000,
    'program_id': '',
    'accounts': [],
}

class RetentionChain:
    def __init__(self):
        self.pair_reads = {}
        self.head = 100
        self.timestamp = int(time.time())
        self.stale_height = 90
        self.stale_timestamp = self.timestamp - 600
        self.stale_head_reads = 0
        self.issued_headers = {}

    def complete_pair(self):
        # Reserve-only V2 cannot produce a funded ExactOut quote. Replay one
        # original complete pair at each synthetic empty-block header.
        fixture = (ROOT / 'integration/test/contracts/v2-exact-out.json').read_bytes()
        reference = json.loads(fixture)
        case = reference['cases'][0]
        pair = case['pools'][0]
        for read in case['source']['reads']:
            method, params = read['method'], read['params']
            if method == 'eth_getCode':
                code = reference['code_ledger'][read['result_code_sha256']]
                self.pair_reads[method, params[0]] = code
            elif method == 'eth_call':
                self.pair_reads[method, params[0]['to'], params[0]['data']] = read['result']
            elif method == 'eth_getStorageAt':
                self.pair_reads[method, params[0], int(params[1], 16)] = read['result']
        profile = dict(id=pair['pool_id'], protocol=pair['protocol'], token0=pair['token0'],
                       token1=pair['token1'], fee_numerator=pair['fee_numerator'],
                       fee_denominator=pair['fee_denominator'], program_id='', accounts=[],
                       v2=dict(expected_factory=pair['v2']['factory'],
                               expected_code_sha256=pair['v2']['code_sha256']))
        return profile, pair, reference['context'], hashlib.sha256(fixture).hexdigest()

    def provider(self, stale=False):
        chain = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                query = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                method, params = query['method'], query['params']
                result = None
                if method == 'eth_chainId':
                    result = '0x7a69'
                elif method == 'eth_getBlockByNumber':
                    if params[0] == 'latest':
                        number = chain.stale_height if stale else chain.head
                        if stale:
                            chain.stale_head_reads += 1
                    else:
                        number = int(params[0], 16)
                    block_hash = GENESIS if number == 0 else f'0x{number:064x}'
                    # Advancing the synthetic head cannot rewrite an already
                    # served block, including reads by the restarted owner.
                    timestamp = chain.issued_headers.setdefault(
                        block_hash, chain.stale_timestamp if number == chain.stale_height else chain.timestamp)
                    result = {
                        'number': hex(number), 'hash': block_hash,
                        'parentHash': GENESIS if number <= 1 else f'0x{number - 1:064x}',
                        'timestamp': hex(timestamp),
                        'transactions': [],
                        'receiptsRoot': EMPTY_RECEIPTS_ROOT,
                    }
                elif chain.pair_reads and method in ('eth_call', 'eth_getCode', 'eth_getStorageAt'):
                    anchor = params[-1]
                    if (isinstance(anchor, dict) and anchor.get('requireCanonical') is True
                            and anchor.get('blockHash') in chain.issued_headers):
                        if method == 'eth_call' and set(params[0]) == {'to', 'data'}:
                            result = chain.pair_reads.get((method, params[0]['to'], params[0]['data']))
                        elif method == 'eth_getCode':
                            result = chain.pair_reads.get((method, params[0]))
                        elif method == 'eth_getStorageAt':
                            result = chain.pair_reads.get((method, params[0], int(params[1], 16)))
                elif method == 'eth_call':
                    call, anchor = params
                    if (call['to'] == RETENTION_POOL['id'] and anchor.get('requireCanonical') is True
                            and anchor.get('blockHash') in chain.issued_headers):
                        tokens = {'0x0dfe1681': 'token0', '0xd21220a7': 'token1'}
                        if call['data'] in tokens:
                            result = '0x' + RETENTION_POOL[tokens[call['data']]][2:].rjust(64, '0')
                        elif call['data'] == '0x0902f1ac':
                            timestamp = chain.issued_headers[anchor['blockHash']]
                            result = f'0x{1000000:064x}{1000000:064x}{timestamp:064x}'
                elif method == 'eth_getBlockReceipts':
                    result = []
                response = {'jsonrpc': '2.0', 'id': query['id']}
                if result is None:
                    response['error'] = {'code': -32601, 'message': 'unsupported fixture request'}
                else:
                    response['result'] = result
                data = json.dumps(response).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server

def binary_fingerprint():
    return {name:hashlib.sha256((ROOT/name).read_bytes()).hexdigest() for name in BINARIES}

def require(ok, message):
    if not ok:
        raise AssertionError(message)

@contextmanager
def stalled_owner_bootstrap():
    requested = threading.Event()
    release = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != '/internal/chains/evm:31337/bootstrap':
                self.send_error(404)
                return
            requested.set()
            release.wait()

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}', requested
        finally:
            release.set()
            server.shutdown()
            thread.join()


@contextmanager
def pending_peer_checkpoint(peer, path, token, expected):
    """Hold the real peer reply until the serving router has been probed."""
    pending = threading.Event()
    release = threading.Event()

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_GET(self):
            if self.path != path or self.headers.get('Authorization') != 'Bearer ' + token:
                self.send_error(403)
                return
            request = urllib.request.Request(peer + path, headers={'Authorization': 'Bearer ' + token})
            opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())
            with opener.open(request, timeout=3) as response:
                data = response.read(65537)
            if len(data) > 65536 or json.loads(data) != expected:
                self.send_error(502)
                return
            pending.set()
            if not release.wait(15):
                self.send_error(504)
                return
            self.send_response(200)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        worker = threading.Thread(target=server.serve_forever, daemon=True)
        worker.start()
        try:
            yield f'http://127.0.0.1:{server.server_port}', pending, release
        finally:
            release.set()
            server.shutdown()
            worker.join()


def owner_cursor(base, token, *, chain='evm:31337', topic=TOPIC, context=None):
    request = urllib.request.Request(
        f'{base}/internal/chains/{chain}/bootstrap',
        headers={'Authorization': 'Bearer ' + token},
    )
    opener = urllib.request.urlopen if context is None else urllib.request.build_opener(
        urllib.request.ProxyHandler({}), urllib.request.HTTPSHandler(context=context), NoRedirect()).open
    with opener(request, timeout=3) as response:
        raw = response.read(8 * 1024**2 + 1)
    require(len(raw) <= 8 * 1024**2, 'owner bootstrap exceeded the payload limit')
    proto = ROOT / 'common/protoc/proto'
    decoded = subprocess.run(
        ['protoc', '--proto_path=' + str(proto), '--decode=dex.v1.OwnerBootstrap',
         str(proto / 'dex/v1/state.proto')],
        input=raw, capture_output=True, check=True,
    ).stdout.decode()
    cursor = re.search(r'^cursor \{\n  topic: "([^"]+)"\n  next_offset: ([0-9]+)\n\}', decoded, re.M)
    require(cursor and cursor[1] == topic, 'missing partition-zero owner cursor')
    return int(cursor[2])

def topic_offset(infra, time_option, *, topic=TOPIC):
    output = infra.kafka_command([
        'kafka-get-offsets.sh', '--bootstrap-server', infra.broker,
        '--topic', topic, '--time', time_option,
    ])
    match = re.search(rf'^{re.escape(topic)}:0:([0-9]+)$', output, re.M)
    require(match, f'Kafka offset missing for {time_option}: {output}')
    return int(match[1])

def expire_owner_cursor(infra, root, cursor, *, topic=TOPIC):
    low_before = topic_offset(infra, 'earliest', topic=topic)
    end = topic_offset(infra, 'latest', topic=topic)
    require(low_before <= cursor < end, (low_before, cursor, end))
    offsets = root / 'retention-offsets.json'
    offsets.write_text(json.dumps({
        'partitions': [{'topic': topic, 'partition': 0, 'offset': end}],
        'version': 1,
    }))
    path = str(offsets)
    if infra.kafka_container:
        path = '/tmp/xone-retention-offsets.json'
        infra.docker(['cp', offsets, f'{infra.kafka_container}:{path}'])
    infra.kafka_command([
        'kafka-delete-records.sh', '--bootstrap-server', infra.broker,
        '--offset-json-file', path,
    ])
    low_after = topic_offset(infra, 'earliest', topic=topic)
    require(low_after == end and low_after > cursor, (cursor, low_after, end))
    return low_before, low_after

def raw_options(path, payload):
    return {'sink_path':str(path), 'sink_max_bytes_per_chain':2*1024**3,
        'sink_max_records_per_chain':100000, 'interval_ms':500,
        'timeout_ms':3000, 'replay_timeout_ms':15000, 'keep_ms':0,
        'target_bytes':384*1024**2, 'max_scan':64, 'max_archive':64,
        'max_reclaims':64, 'max_raw_bytes':min(payload*2,32*1024**2),
        'max_decoded_bytes':min(payload*2,32*1024**2), 'max_page_records':100,
        'max_request_bytes':8192, 'max_pins_per_capture':4096,
        'decoder_version':'staged-state/public-adapter-v1'}

def audit_peer_owner(path, offset, reference, previous):
    # Read only this process lifetime, including events emitted during shutdown.
    # The only expected takeover is the restarted owner's revoked journal tail.
    baselines, takeovers = [], []
    with path.open('rb') as stream:
        stream.seek(offset)
        for line in stream:
            entry = json.loads(line)
            event = entry['event']
            require(entry['level'] == 'info' and not event.endswith('_failed'),
                    ('unexpected peer owner event', event, entry['timestamp_ms']))
            fields = entry['fields']
            if event == 'baseline_committed':
                baselines.append((fields['journal_seq'], fields['online_generation']))
            elif event.startswith('standby_takeover_'):
                require(not baselines and event in ('standby_takeover_full_tail', 'standby_takeover_anchor_verified'),
                        'unexpected owner takeover during peer recovery')
                takeovers.append(fields['journal_seq'])
    expected_tail = [] if previous is None else [previous['journal_seq'] + 1]
    require(takeovers == expected_tail, ('unexpected peer owner takeover sequence', takeovers))
    require(baselines == [(reference['journal_seq'], reference['online_generation'])],
            ('peer owner baseline did not match the quote', baselines))
    if previous is None:
        require(reference['journal_seq'] == 1 and reference['online_generation'] == 1,
                'initial peer anchor was not the first baseline')
    else:
        require(reference['journal_seq'] == expected_tail[0] + 1
                and reference['online_generation'] == previous['online_generation'] + 1
                and reference['writer_epoch'] == previous['writer_epoch'] + 1,
                'unexpected journal advance or extra writer acquisition')
    return {'journal_seq': reference['journal_seq'], 'writer_epoch': reference['writer_epoch'],
            'takeover_journal_seqs': takeovers, 'unexpected_failures': 0}

def recovery_metrics(router, token):
    request = urllib.request.Request(router + '/metrics', headers={'Authorization': 'Bearer ' + token})
    with urllib.request.urlopen(request, timeout=3) as response:
        metrics = response.read(65536).decode()
    require('xone_first_successful_quote_seconds' in metrics, 'normal quote recovery metric missing')
    return metrics[:4096]

def finish_report(report, target, metrics):
    report['metrics_observation'] = metrics
    require(source_hash() == report['source_tree_sha256'], 'core source changed during recovery process run')
    require(binary_fingerprint() == report['binary_sha256'], 'normal binaries changed during recovery process run')
    report.update(passed=True, state='LOCAL_RECOVERY_PROCESS_SCOPE_VERIFIED', completed_at_unix_ms=int(time.time() * 1000))
    write_result(target, report)
    print(json.dumps({
        'passed': True,
        'cases': len(report['cases']),
        **{key: report[key] for key in ('retention', 'standby', 'peer_recovery') if key in report},
        'all_requested_features_complete': False,
    }))
    return report

def run(retention_only=False, offline_seconds=0, standby_takeover=False, peer_recovery=False):
    OUT.mkdir(exist_ok=True)
    report={'schema_version':1, 'state':'RUNNING', 'passed':False,
        'all_requested_features_complete':False, 'production_ready':False,
        'authority':'controlled public-style RPC; actual PG/Kafka and normal Go/quote binaries',
        'source_tree_sha256':source_hash(), 'started_at_unix_ms':int(time.time()*1000),
        'hours_are_height_gap_equivalents':True, 'cases':[],
        'binary_sha256':binary_fingerprint(),
        'runner_sha256':hashlib.sha256(Path(__file__).read_bytes()).hexdigest()}
    if retention_only or standby_takeover or peer_recovery:
        report_name = (
            f'r04-retention-{offline_seconds}s-wallclock.json'
            if offline_seconds else 'r04-retention-normal-process.json'
        )
        if standby_takeover:
            report_name = 'r04-standby-takeover-normal-process.json'
        if peer_recovery:
            report_name = 'r04-peer-recovery-normal-process.json'
        target = OUT / report_name
        chain = RetentionChain()
        pools = [RETENTION_POOL]
        expected_amount = str(10000 * 997 * 1000000 // (1000000 * 1000 + 10000 * 997))
        if peer_recovery:
            profile, pair, wallet, fixture_hash = chain.complete_pair()
            pools = [profile]
            rin, rout = int(pair['reserve0']), int(pair['reserve1'])
            swap = pair['v2']['swap']
            require((int(swap['raw_balance0']), int(swap['raw_balance1'])) == (rin, rout),
                    'peer fixture must not include excess balances')
            require((pair['fee_numerator'], pair['fee_denominator']) == (3, 1000), 'unexpected V2 fee')
            expected_amount = str(10000 * 997 * rout // (rin * 1000 + 10000 * 997))
            target_out = 10003
            required_in = rin * target_out * 1000 // ((rout - target_out) * 997) + 1
        servers = [chain.provider(stale=True), chain.provider()]
        report['authority'] = 'controlled single-pool RPC with empty blocks; actual PG/Kafka and normal Go/quote binaries'
    else:
        from receipt_witness_smoke import Chain, NAMES, profile, oracle
        from reorg_smoke import await_condition
        target = TARGET
        chain = Chain()
        servers = [chain.provider(), chain.provider(True)]
        pools = [profile(name)[0] for name in NAMES]
        expected_amount = oracle('uniswap-v2', True)
    write_result(target, report)
    processes={};logs={}
    try:
        with Infrastructure(topics=(TOPIC,), docker_tmpfs=peer_recovery) as infra, tempfile.TemporaryDirectory(prefix='xone-r01-r04-rto-') as directory:
            root=Path(directory);token=secrets.token_urlsafe(32)
            names={'go':'chain-parser-go','router1':'dex-router','router2':'dex-router'}
            if standby_takeover:
                names['standby'] = 'chain-parser-go'
            ports={alias:port()for alias in names};configs={}
            def base(alias):return f'http://127.0.0.1:{ports[alias]}'
            for alias,name in names.items():
                cfg=config_for(name,root/alias,token,ports[alias])
                cfg['chains']=[c for c in cfg['chains']if c['key']=='evm:31337']
                source_urls = [base('go')]
                if standby_takeover:
                    source_urls.append(base('standby'))
                cfg['journal'].update(transport='kafka',source_urls=source_urls,poll_interval_ms=100,request_timeout_ms=15000)
                cfg['journal']['kafka'].update(brokers=[infra.broker],topics={'evm:31337':TOPIC},replica_id=alias,transaction_timeout_ms=4000)
                cfg['control'].update(backend='disabled'if name=='dex-router'else'postgres',dsn_file=''if name=='dex-router'else str(infra.dsnfile),instance_id=alias,lease_ttl_ms=30000,renewal_ms=1000,min_commit_remaining_ms=7000)
                cfg['startup'].update(max_baseline_age_ms=180000,max_tail_blocks=128)
                cfg['history']['enabled']=False
                if name == 'chain-parser-go':
                    cfg['chains'][0].update(genesis_hash=GENESIS,confirmation_tag='latest',auto_reorg_window=4,rpc_urls=[f'http://127.0.0.1:{s.server_port}'for s in servers],pools=pools)
                    payload=cfg['journal']['max_payload_bytes']
                    cfg['journal']['raw_evidence']={'max_bytes':512*1024**2,'max_records':100000,'max_record_bytes':payload*4+16384}
                    cfg['journal']['raw_maintenance']=raw_options(root/alias/'cold-evidence',payload)
                    if peer_recovery:
                        # Both heads are static until the owner exits. Keep raw
                        # recording enabled but defer archival and immediate GC.
                        cfg['journal']['raw_maintenance']['interval_ms'] = PEER_MAINTENANCE_INTERVAL_MS
                        cfg['journal']['poll_interval_ms'] = PEER_OWNER_POLL_MS
                else:
                    cfg['routing'].update(max_state_age_ms=180000,quote_ttl_ms=60000)
                    if peer_recovery:
                        cfg['logging']['level'] = 'debug'
                    if peer_recovery and alias == 'router2':
                        peer = base('router1')
                        cfg['journal']['checkpoint_peer_urls'] = [peer]
                        cfg['journal']['source_auth_tokens'] = {url: token for url in [*source_urls, peer]}
                configs[alias]=save_config(root/alias/'config',cfg)
            owner_offset, owner_started = 0, 0.0
            def start(alias):
                nonlocal owner_offset, owner_started
                logs[alias]=(OUT/f'r01-r04-rto-{alias}.log').open('ab')
                if peer_recovery and alias == 'go':
                    owner_offset = logs[alias].tell()
                    owner_started = time.monotonic()
                processes[alias]=subprocess.Popen(service_command(names[alias],configs[alias]),cwd=ROOT/names[alias],stdout=logs[alias],stderr=subprocess.STDOUT)
            def stop(alias, crash=False):
                p=processes.pop(alias,None)
                if p:
                    if crash:
                        p.kill()
                    else:
                        p.terminate()
                    try:p.wait(timeout=15)
                    except subprocess.TimeoutExpired:p.kill();p.wait()
                stream=logs.pop(alias,None)
                if stream:stream.close()
            def status(alias):return http(base(alias)+'/internal/chains/evm:31337/status',token)[1]
            def stop_peer_owner(reference, previous=None):
                crash = previous is not None
                require(status('go')['snapshot_ref'] == reference, 'owner no longer serves the quoted snapshot')
                process = processes['go']
                path = Path(logs['go'].name)
                stop('go', crash=crash)
                require(process.returncode == (-signal.SIGKILL if crash else 0), 'unexpected owner exit')
                require((time.monotonic() - owner_started) * 1000 < PEER_MAINTENANCE_INTERVAL_MS,
                        'owner ran beyond the deferred maintenance window')
                return audit_peer_owner(path, owner_offset, reference, previous)
            def request_quote(alias, verification):
                pool = pools[0]
                body={'chainKey':'evm:31337','kind':'EXACT_IN','sellToken':pool['token0'],'buyToken':pool['token1'],'sellAmount':'10000','caller':pool['token0'],'recipient':pool['token1'],'slippageBps':50,'verification':verification}
                if peer_recovery:
                    body.update(caller=wallet['sender'], recipient=wallet['recipient'])
                return http(base(alias)+'/v1/quote',token,body)
            def quote(alias, expected=200):
                code,value=request_quote(alias, 'FAST')
                require(code==expected,(alias,code,value))
                if expected == 200:
                    require(value['grossBuyAmount'] == expected_amount, value)
                return value
            try:
                start('go');wait(base('go')+'/health/ready')
                for alias in ['router1','router2']:start(alias);wait(base(alias)+'/health/live');wait_scope(base(alias),token,'evm:31337')
                old=quote('router1')
                if peer_recovery:
                    path = '/internal/chains/evm:31337/peer-checkpoint'
                    require(http(base('router1') + path)[0] == 401, 'peer checkpoint allowed anonymous access')
                    stop('router2')
                    code, initial_peer = http(base('router1') + path, token)
                    require(code == 200 and initial_peer['reference'] == old['snapshotRef'],
                            'missing initial peer anchor before planned revocation')
                    graceful = stop_peer_owner(old['snapshotRef'])
                    deadline = time.monotonic() + 15
                    while http(base('router1') + path, token)[0] != 503:
                        require(time.monotonic() < deadline, 'graceful owner stop did not revoke the peer anchor')
                        time.sleep(0.05)
                    start('router2')
                    wait(base('router2') + '/health/live')
                    quote('router2', 503)
                    stop('router2')

                    chain.head += 300
                    chain.timestamp = int(time.time())
                    start('go')
                    wait(base('go') + '/health/ready')
                    wait_scope(base('router1'), token, 'evm:31337')
                    current = quote('router1')
                    require(current['onlineGeneration'] > old['onlineGeneration'], 'owner restart reused a generation')
                    code, peer_anchor = http(base('router1') + path, token)
                    require(code == 200 and peer_anchor['reference'] == current['snapshotRef'],
                            'live quote replica did not serve the committed anchor')
                    crashed = stop_peer_owner(current['snapshotRef'], old['snapshotRef'])
                    code, remaining_peer = http(base('router1') + path, token)
                    require(code == 200 and remaining_peer == peer_anchor,
                            ('peer lost its anchor after owner crash', code, remaining_peer))
                    samples = []
                    def sample(alias, phase, exact_in=None):
                        exact_in = quote(alias) if exact_in is None else exact_in
                        request = dict(chainKey='evm:31337', kind='EXACT_OUT',
                            sellToken=profile['token0'], buyToken=profile['token1'],
                            caller=wallet['sender'], recipient=wallet['recipient'],
                            buyAmount=str(target_out), maxSellAmount=str(required_in * 2),
                            slippageBps=50, verification='FAST')
                        code, exact_out = http(base(alias) + '/v1/quote-exact-out', token, request)
                        require(code == 200, (phase, alias, code, exact_out.get('error')))
                        for result, kind, sold, bought in [
                                (exact_in, 'EXACT_IN', '10000', expected_amount),
                                (exact_out, 'EXACT_OUT', str(required_in), str(target_out))]:
                            require(result['kind'] == kind and result['snapshotRef'] == peer_anchor['reference']
                                    and result['quoteViewId'] == current['quoteViewId']
                                    and result['consumedIn'] == sold and result['grossBuyAmount'] == bought
                                    and result['refund'] == '0', (phase, alias, kind, 'snapshot or amount mismatch'))
                        require(exact_in['quality']['historyGaps'] == current['quality']['historyGaps'],
                                (phase, alias, 'history gap mismatch'))
                        require(exact_out['requiredSellAmount'] == str(required_in)
                                and exact_out['buyAmount'] == str(target_out), 'ExactOut input mismatch')
                        samples.append(dict(phase=phase, replica=alias, quote_view_id=exact_in['quoteViewId'],
                            snapshot_ref=exact_in['snapshotRef'], exact_in_gross_buy=exact_in['grossBuyAmount'],
                            exact_out_required_sell=exact_out['requiredSellAmount']))

                    sample('router1', 'before')
                    original = json.loads(configs['router2'].read_text())
                    with pending_peer_checkpoint(base('router1'), path, token, peer_anchor) as (gate, pending, release):
                        cfg = json.loads(configs['router2'].read_text())
                        cfg['journal']['checkpoint_peer_urls'] = [gate]
                        auth = cfg['journal']['source_auth_tokens']
                        auth[gate] = auth.pop(base('router1'))
                        save_config(configs['router2'].parent, cfg)
                        started = time.monotonic()
                        start('router2')
                        wait(base('router2') + '/health/live')
                        require(pending.wait(15), 'cold replica never requested a matching live peer checkpoint')
                        require(http(base('router2') + '/health/ready')[0] == 503, 'ready before checkpoint')
                        sample('router1', 'checkpoint_pending')
                        require(http(base('router2') + '/health/ready')[0] == 503, 'ready during checkpoint wait')
                        released = time.monotonic()
                        release.set()
                        wait_scope(base('router2'), token, 'evm:31337')
                        scope_ms = int((time.monotonic() - started) * 1000)
                        restored = quote('router2')
                        quote_ms = int((time.monotonic() - started) * 1000)
                        sample('router2', 'restored', restored)
                        sample('router1', 'after')
                    require(restored['snapshotRef'] == peer_anchor['reference'], 'cold quote changed the peer anchor')
                    gaps = current['quality']['historyGaps']
                    require(gaps and restored['quality']['historyGaps'] == gaps, 'cold quote lost the history gap')
                    code, restored_anchor = http(base('router2') + path, token)
                    require(code == 200 and restored_anchor == peer_anchor, 'cold replica did not retain the committed cursor')
                    metrics = recovery_metrics(base('router2'), token)
                    stop('router2')
                    save_config(configs['router2'].parent, original)
                    stop('router1')
                    start('router2')
                    wait(base('router2') + '/health/live')
                    require(http(base('router2') + '/health/ready')[0] == 503, 'cold replica ready without configured sources')
                    quote('router2', 503)
                    report['peer_recovery'] = {
                        'restart_scope': 'owner and quote processes only; PostgreSQL and Kafka remain running',
                        'postgres_storage': 'private Docker tmpfs, 256 MiB data' if infra.pg_container else 'native temporary directory',
                        'kafka_storage': 'private Docker tmpfs, 256 MiB' if infra.kafka_container else 'native temporary directory',
                        'storage_restart_durability_verified': False,
                        'raw_maintenance_interval_ms': PEER_MAINTENANCE_INTERVAL_MS,
                        'raw_maintenance_scope': 'recording enabled; archival and reclamation deferred and untested',
                        'owner_poll_interval_ms': PEER_OWNER_POLL_MS,
                        'owner_audit': {'graceful_stop': graceful, 'forced_stop': crashed},
                        'snapshot_ref': peer_anchor['reference'], 'cursor': peer_anchor['cursor'],
                        'history_gaps': gaps, 'first_qualified_scope_ms': scope_ms,
                        'first_successful_quote_ms': quote_ms, 'quote_verification': restored['verification']['level'],
                        'cold_quote_after_graceful_revocation_http_status': 503,
                        'cold_quote_without_sources_http_status': 503,
                        'checkpoint_release_ms_since_start': int((released - started) * 1000),
                        'v2_fixture_sha256': fixture_hash, 'pool_id': profile['id'],
                        'reserve0': str(rin), 'reserve1': str(rout), 'fee': '3/1000',
                        'exact_in_sell': '10000', 'exact_out_buy': str(target_out),
                        'quote_continuity': samples,
                    }
                    return finish_report(report, target, metrics)
                if standby_takeover:
                    start('standby')
                    wait(base('standby') + '/health/live')
                    require(http(base('standby') + '/health/ready')[0] == 503, 'standby published without the lease')
                    previous = old['snapshotRef']
                    stop('router2')
                    started = time.monotonic()
                    stop('go')
                    chain.head += 300
                    chain.timestamp = int(time.time())
                    wait(base('standby') + '/health/ready')
                    deadline = time.monotonic() + 25
                    standby_status = status('standby')
                    while standby_status.get('snapshot_ref', {}).get('block', {}).get('number_or_slot') != chain.head:
                        require(time.monotonic() < deadline, 'standby did not select the current head')
                        time.sleep(0.05)
                        standby_status = status('standby')
                    scope_ms = int((time.monotonic() - started) * 1000)
                    owner = standby_status['snapshot_ref']
                    require(owner['writer_epoch'] > previous['writer_epoch'], 'standby did not acquire a new writer epoch')
                    require(owner['online_generation'] > previous['online_generation'], 'standby did not publish a new generation')
                    with stalled_owner_bootstrap() as (stalled, requested):
                        router_config = json.loads(configs['router2'].read_text())
                        journal = router_config['journal']
                        primary = journal['source_urls'][0]
                        journal['source_urls'][0] = stalled
                        journal['source_auth_tokens'][stalled] = journal['source_auth_tokens'].pop(primary)
                        save_config(configs['router2'].parent, router_config)
                        cold_started = time.monotonic()
                        start('router2')
                        wait(base('router2') + '/health/live')
                        wait_scope(base('router2'), token, 'evm:31337')
                        cold_scope_ms = int((time.monotonic() - cold_started) * 1000)
                        restored = quote('router2')
                        cold_quote_ms = int((time.monotonic() - cold_started) * 1000)
                        quote_ms = int((time.monotonic() - started) * 1000)
                        require(requested.is_set(), 'cold replica did not attempt the stalled primary')
                        require(cold_quote_ms < journal['request_timeout_ms'],
                                'cold quote waited for the primary checkpoint timeout')
                    require(restored['snapshotRef'] == owner, 'cold quote did not recover from standby')
                    gaps = standby_status['history_gaps']
                    require(gaps and restored['quality']['historyGaps'] == gaps, 'takeover hid the history gap')
                    deadline = time.monotonic() + 25
                    while status('router1').get('snapshot_ref') != owner:
                        require(time.monotonic() < deadline, 'running replica did not follow the standby journal')
                        time.sleep(0.05)
                    live = quote('router1')
                    require(live['snapshotRef'] == owner, 'running quote replica did not converge on standby')
                    report['standby'] = {
                        'previous_writer_epoch': previous['writer_epoch'],
                        'writer_epoch': owner['writer_epoch'],
                        'generation': owner['online_generation'],
                        'current_height': chain.head,
                        'history_gaps': gaps,
                        'first_qualified_scope_ms': scope_ms,
                        'first_successful_quote_ms': quote_ms,
                        'cold_scope_with_primary_stalled_ms': cold_scope_ms,
                        'cold_quote_with_primary_stalled_ms': cold_quote_ms,
                        'primary_checkpoint_timeout_ms': journal['request_timeout_ms'],
                        'quote_verification': restored['verification']['level'],
                    }
                    return finish_report(report, target, recovery_metrics(base('router2'), token))
                cases = [] if retention_only else [(1, False), (24, False), (720, False), (720, True)]
                for hours,empty in cases:
                    stop('go')
                    if empty:
                        state=root/'go/state/evm-31337'
                        require(state.is_dir(),'empty-store experiment missing existing owner KV')
                        shutil.rmtree(state)
                    old_head=chain.head;chain.head+=hours*300;chain.timestamp=int(time.time())
                    before_receipts=chain.receipts;started=time.monotonic();start('go');wait(base('go')+'/health/ready')
                    scope_ms=int((time.monotonic()-started)*1000)
                    for alias in ['router1','router2']:
                        await_condition(lambda alias=alias:status(alias).get('snapshot_ref',{}).get('block',{}).get('number_or_slot')==chain.head,'HEAD_FIRST scope did not converge')
                    quoted=quote('router1');quote_ms=int((time.monotonic()-started)*1000)
                    require(quoted['onlineGeneration']>old['onlineGeneration'],'restart reused old generation')
                    require(chain.receipts-before_receipts<=8,'restart caught up the historical receipt range')
                    source=http(base('go')+'/internal/chains/evm:31337/source-status',token)[1]
                    history=source.get('history',{})
                    require(history.get('Enabled')is False or history.get('enabled')is False,('history pause was not visible',history))
                    require(http(base('go')+'/internal/chains/evm:31337/raw/status',token)[0]==200,'raw lifecycle not mounted')
                    case={'equivalent_offline_hours':hours,'empty_owner_kv':empty,'old_height':old_head,'current_height':chain.head,'first_qualified_scope_ms':scope_ms,'first_successful_quote_ms':quote_ms,'online_generation':quoted['onlineGeneration'],'receipt_calls_during_restore':chain.receipts-before_receipts,'history_paused':True,'quote_verification':quoted['verification']['level'],'wallclock_downtime_simulated':False}
                    report['cases'].append(case);write_result(target,report);old=quoted
                expired = owner_cursor(base('go'), token)
                old_height = chain.head
                for alias in ['router1', 'router2', 'go']:
                    stop(alias)
                offline_started = time.monotonic()
                if offline_seconds:
                    report['planned_offline_seconds'] = offline_seconds
                    report['all_services_stopped_at_unix_ms'] = int(time.time() * 1000)
                    report['state'] = 'SERVICES_OFFLINE'
                    write_result(target, report)
                low_before, low_after = expire_owner_cursor(infra, root, expired)
                if offline_seconds:
                    time.sleep(max(0, offline_seconds - (time.monotonic() - offline_started)))
                observed_offline_ms = int((time.monotonic() - offline_started) * 1000)
                require(observed_offline_ms >= offline_seconds * 1000, 'offline interval was too short')
                report['state'] = 'RUNNING'
                write_result(target, report)
                start('router1')
                wait(base('router1') + '/health/live')
                require(http(base('router1') + '/health/ready')[0] == 503, 'cold router ready without owner')
                quote('router1', 503)
                chain.head += max(300, offline_seconds // 12)
                chain.timestamp = int(time.time())
                started = time.monotonic()
                start('go')
                wait(base('go') + '/health/ready')
                wait_scope(base('router1'), token, 'evm:31337')
                scope_ms = int((time.monotonic() - started) * 1000)
                quoted = quote('router1')
                quote_ms = int((time.monotonic() - started) * 1000)
                verified_status, verified = request_quote('router1', 'VERIFIED')
                verified_ms = None
                if verified_status == 200:
                    require(verified['verification']['level'] == 'VERIFIED' and verified['verification']['success'] is True,
                            'VERIFIED request returned without successful independent verification')
                    require(verified['snapshotRef'] == quoted['snapshotRef'] and verified['grossBuyAmount'] == expected_amount,
                            'VERIFIED quote did not match the recovered scope and expected amount')
                    verified_ms = int((time.monotonic() - started) * 1000)
                recovery_status, recovered = http(base('router1') + '/internal/chains/evm:31337/status', token)
                require(recovery_status == 200, 'recovered router status unavailable')
                recovery = recovered['recovery']
                require(recovery['first_successful_quote_ms'] is not None, 'router missed first available quote')
                if verified_ms is None:
                    require(recovery['first_verified_quote_ms'] is None and recovery['first_verified_quote_generation'] is None,
                            'router counted an unverified quote as verified')
                else:
                    require(recovery['first_verified_quote_ms'] >= recovery['first_successful_quote_ms']
                            and recovery['first_verified_quote_generation'] == quoted['onlineGeneration'],
                            'router verification timing does not match the recovered generation')
                restored = owner_cursor(base('go'), token)
                owner = status('go')
                gaps = owner['history_gaps']
                require(restored > low_after, (restored, low_after))
                require(owner['snapshot_ref']['block']['number_or_slot'] == chain.head,
                        'owner did not choose the current source')
                require(quoted['onlineGeneration'] > old['onlineGeneration'], 'retention restart reused a generation')
                require(quoted['snapshotRef'] == owner['snapshot_ref'], 'quote did not bind the owner reference')
                require(gaps and quoted['quality']['historyGaps'] == gaps, 'owner history gap missing from quote')
                chain.head += 1
                deadline = time.monotonic() + 25
                while True:
                    _, state = http(base('router1') + '/internal/chains/evm:31337/status', token)
                    if state.get('snapshot_ref', {}).get('block', {}).get('number_or_slot') == chain.head:
                        break
                    require(time.monotonic() < deadline, 'router did not follow the journal after retention recovery')
                    time.sleep(0.05)
                continued = quote('router1')
                require(continued['onlineGeneration'] == quoted['onlineGeneration'], 'live block changed generation')
                require(continued['quality']['historyGaps'] == gaps, 'live block lost the history gap')
                report['retention'] = {
                    'expired_cursor': expired, 'restored_cursor': restored,
                    'low_watermark_before': low_before, 'low_watermark_after': low_after,
                    'old_height': old_height, 'current_height': chain.head - 1,
                    'followed_height': chain.head, 'history_gaps': gaps,
                    'online_generation': quoted['onlineGeneration'],
                    'history_paused': True, 'wallclock_downtime_simulated': False,
                    'requested_offline_ms': offline_seconds * 1000,
                    'observed_offline_ms': observed_offline_ms,
                    'first_qualified_scope_ms': scope_ms, 'first_successful_quote_ms': quote_ms,
                    'quote_verification': quoted['verification']['level'],
                    'first_verified_quote_ms': verified_ms,
                    'router_startup_timing': recovery,
                    'verified_quote_attempt': {'http_status': verified_status, 'error': verified.get('error')},
                }
                if retention_only:
                    require(chain.stale_head_reads >= 2, 'primary staleness was not presented')
                    report['retention']['stale_primary_head_reads'] = chain.stale_head_reads
                write_result(target, report)
                return finish_report(report, target, recovery_metrics(base('router1'), token))
            finally:
                for alias in list(processes):stop(alias)
    except BaseException as error:
        report.update(state='FAILED',error=str(error),error_type=type(error).__name__,completed_at_unix_ms=int(time.time()*1000));write_result(target,report);raise
    finally:
        for server in servers:
            server.shutdown()
            server.server_close()
            if hasattr(server, 'upstream'):
                server.upstream.shutdown()
                server.upstream.server_close()

if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    scenario = parser.add_mutually_exclusive_group()
    scenario.add_argument('--retention-only', action='store_true', help='run the single-pool retention scenario')
    scenario.add_argument('--standby-takeover', action='store_true', help='exercise single-pool takeover by a separate Go owner')
    scenario.add_argument('--peer-recovery', action='store_true', help='recover a cold quote replica through a healthy peer and Kafka')
    parser.add_argument('--offline-seconds', type=int, default=0,
                        help='minimum time both owner and quote processes must stay stopped')
    args = parser.parse_args()
    if args.offline_seconds < 0 or (args.offline_seconds and not args.retention_only):
        parser.error('--offline-seconds requires --retention-only and a nonnegative value')
    run(args.retention_only, args.offline_seconds, args.standby_takeover, args.peer_recovery)

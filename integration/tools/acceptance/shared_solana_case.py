"""One historical Solana pool behind the shared EVM/Solana Router."""
from contextlib import contextmanager, ExitStack
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time

from configuration import save_config
from bank_grid_parity import canonical
import r01_public_catalog_solana_process as bank
from r01_public_catalog_solana_rebuild import require


CATALOG = bank.BASE / 'recapture-2026-11-28.JK5g7GVQ/catalog.json'
BANK_DIRECTORY = bank.BASE / 'solana-rebuild/recapture-2026-11-28'
CHAIN_PATH = '/internal/chains/' + bank.CHAIN


def bound_window(observations):
    from shared_evm_replay import common_window
    solana = observations[bank.CHAIN]
    return common_window({**observations, bank.CHAIN: dict(
        solana, rows=[row['bound'] for row in solana['rows']])})


def estimate_request_hash(request):
    # The address-free response omits the flight digest sent to quote_trace.
    amounts = (dict(ExactIn=dict(sell=request['sellAmount'])) if request['kind'] == 'EXACT_IN'
               else dict(ExactOut=dict(buy=request['buyAmount'], max_sell=request['maxSellAmount'])))
    return canonical([request['chainKey'], dict(
        sell_token=request['sellToken'], buy_token=request['buyToken'], constraints=request.get('constraints'),
        state_policy=request.get('statePolicy'), slippage_bps=request['slippageBps'],
        verification=request['verification'], amounts=amounts)])


def _startup_native(fixture, catalog):
    """Pin the three additional executions to this single fixed Bank instance."""
    references = {}
    for forward, exact_out in ((False, False), (True, True), (False, True)):
        request = bank.quote_grid_request(fixture.manifest['pool'], forward, exact_out)
        start = time.monotonic_ns()
        native = bank.run_native(fixture.manifest, amount=int(request['maxSellAmount' if exact_out else 'sellAmount']),
                                 a_to_b=forward, exact_out=int(request['buyAmount']) if exact_out else None,
                                 catalog=catalog)
        elapsed = time.monotonic_ns() - start
        require(native['controlled_net_recipient_verified'] is True, 'shared-solana-native-execution')
        references[canonical(request)] = native, elapsed

    def lookup(current, source, request):
        key = canonical(request)
        require(current is fixture and source == catalog and key in references, 'shared-solana-native-case')
        return references[key]

    return lookup


def _summary(cell):
    """Only export checked public identities, quantities and request timings."""
    request, bound = cell['request'], cell['bound']
    quote = bound['response']['body']
    route = cell['response']['body']['routes'][0]
    if request['kind'] == 'EXACT_IN':
        path, sold, bought = route['path'], int(request['sellAmount']), cell['native_amount_out']
    else:
        path, sold, bought = route, cell['native_amount_in'], int(request['buyAmount'])
    return dict(
        kind=request['kind'], zero_for_one=path['edges'][0]['zero_for_one'],
        sell_token=request['sellToken'], buy_token=request['buyToken'],
        quote_id=quote['quoteId'], plan_hash=quote['planHash'], request_hash=quote['requestHash'],
        estimate_request_hash=estimate_request_hash(request),
        execution_binding_hash=quote['executionBindingHash'], quote_view_id=quote['quoteViewId'],
        graph_version=quote['graphVersion'], protocol_view_ids=quote['protocolViewIds'],
        search_policy_hash=quote['searchPolicyHash'], amount_in=quote['consumedIn'],
        amount_out=quote['grossBuyAmount'], native_amount_in=sold, native_amount_out=bought,
        native_startup_elapsed_ns=cell['native_startup_elapsed_ns'], native_verified_at_startup=True,
        estimate_sha256=cell['response']['body_sha256'], **cell['response']['timing'],
        bound=dict(quote_sha256=bound['response']['body_sha256'], evidence_sha256=bound['evidence']['body_sha256'],
                   **bound['response']['timing']))


class PauseBankRPC(bank.FixedBankRPC):
    """Allow a local capture to stop the parser during an actual account refresh."""
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.arm_refresh = threading.Event()
        self.refresh_started = threading.Event()
        self.release_refresh = threading.Event()

    def dispatch(self, method, params):
        if method == 'getMultipleAccounts' and self.arm_refresh.is_set():
            self.refresh_started.set()
            require(self.release_refresh.wait(15), 'shared-solana-refresh-release-timeout')
        return super().dispatch(method, params)


class SolanaCase:
    def __init__(self, fixture, native, process, chain, url, token, forward_elapsed_ns, startup_native):
        self.fixture, self.native = fixture, native
        self.process, self.pid = process, process.pid
        self.chain, self.url, self._token = chain, url, token
        self._baseline_hash = None
        self._baseline = None
        self._views = {}
        self._resumed = set()
        self._prior_quotes = {}
        self.forward_elapsed_ns = forward_elapsed_ns
        self._startup_native = startup_native

    def _snapshot(self, router, router_pid, *, after_pause=False):
        require(self.process.poll() is None, 'shared-solana-parser-exited')
        response = bank.read_http(self.url + CHAIN_PATH + '/baseline', self._token)
        if response.get('http_status') != 200:
            return None
        baseline = bank.recorded_http_body(response)
        reference = baseline['reference']
        block = reference['block']
        require(block['number_or_slot'] == self.fixture.slot and block['hash'] == self.fixture.block['blockhash'],
                'shared-solana-fixed-block')
        baseline_hash = canonical(baseline)
        require(self._baseline_hash in (None, baseline_hash), 'shared-solana-baseline-changed')
        self._baseline_hash = baseline_hash
        self._baseline = baseline
        state = bank.read_http(router + CHAIN_PATH + '/status', self._token)
        if not bank.router_scope_ready(state, reference):
            return None
        status = bank.recorded_http_body(state)
        require(status['chain_key'] == bank.CHAIN and status['scope_pool_count'] == 1,
                'shared-solana-router-scope')
        identity = (status['quote_view_id'], status['graph_version'])
        key = (router, router_pid)
        if after_pause:
            # Installing the same checkpoint after suspension creates a new
            # graph on the original Router. No other identity may change.
            previous = self._views.get(key)
            require(previous is not None and key not in self._resumed
                    and type(previous[1]) is int and previous[1] > 0 and type(identity[1]) is int
                    and identity == (previous[0], previous[1] + 1), 'shared-solana-resume-view')
            self._views[key] = identity
            self._resumed.add(key)
            self._prior_quotes.pop(key, None)
        else:
            require(self._views.setdefault(key, identity) == identity, 'shared-solana-view-changed')
        return baseline, status

    def owner_recovery(self, *, require_republication):
        from shared_owner_pause import validate_publications

        initial = self._baseline
        require(initial is not None and not self._resumed, 'shared-solana-initial-required')
        deadline = time.monotonic() + 60
        # Do not sample a stale, still-readable publication on the very first
        # HTTP response after SIGCONT. Let the RPC baseline loop run again.
        with self.fixture.lock:
            cursor = len(self.fixture.trace)
        while time.monotonic() < deadline:
            require(self.process.poll() is None, 'shared-solana-parser-exited')
            time.sleep(.1)
            with self.fixture.lock:
                refreshed = sum(row['request'].get('method') == 'getBlock' and row['error'] is None
                                for row in self.fixture.trace[cursor:])
            if refreshed < 2:
                continue
            owner = self.url + CHAIN_PATH
            response = bank.read_http(owner + '/baseline', self._token)
            if response.get('http_status') == 503:
                continue
            resumed = bank.recorded_http_body(response)
            journal = bank.recorded_http_body(bank.read_http(owner + '/journal?after=0', self._token))
            validate_publications(initial, resumed, journal, require_republication=require_republication)
            if len(journal) == 3:
                old_view, new_view = canonical(initial['reference']), canonical(resumed['reference'])
                require(len(self._views) == 2 and all(view == old_view for view, _ in self._views.values()),
                        'shared-solana-initial-views')
                self._views = {key: (new_view, version) for key, (_, version) in self._views.items()}
                self._baseline_hash = canonical(resumed)
            return dict(initial=initial, resumed=resumed, journal=journal)
        raise bank.VerificationError('shared-solana-refresh-timeout')

    def ready(self, router, *, router_pid, after_pause=False):
        deadline = time.monotonic() + 60
        while self._snapshot(router, router_pid, after_pause=after_pause) is None:
            require(time.monotonic() < deadline, 'shared-solana-startup-timeout')
            time.sleep(.25)

    def rejected(self, router, *, capture_request_id=False, exact_out_first=False):
        """Probe both directions on a cold or suspended replica."""
        pool = self.fixture.manifest['pool']
        rejected = []
        endpoints = ((False, '/v1/quote'), (True, '/v1/quote-exact-out'))
        for exact_out, endpoint in (reversed(endpoints) if exact_out_first else endpoints):
            for forward in (True, False):
                request = bank.quote_grid_request(pool, forward, exact_out)
                start = time.monotonic_ns()
                response = bank.read_http(router + endpoint, self._token, request, capture_request_id=capture_request_id)
                end = time.monotonic_ns()
                body = response.get('body')
                require(response.get('http_status') == 503 and isinstance(body, dict)
                        and body.get('error') == 'CHAIN_NOT_READY', 'shared-solana-cold-quote')
                rejected.append(dict(kind=request['kind'], zero_for_one=forward,
                                     sell_token=request['sellToken'], buy_token=request['buyToken'],
                                     started_ns=start, finished_ns=end, elapsed_ns=end - start,
                                     reply=dict(status=response['http_status'], body=dict(error=body['error']))))
                if capture_request_id:
                    rejected[-1].update(request_id=response['request_id'], request_sha256=canonical(request))
        require(len({(r['kind'], r['sell_token']) for r in rejected}) == 4, 'shared-solana-rejection-coverage')
        return dict(ready=False, rejected=rejected)

    def observe(self, router, *, router_pid, before_quotes=None, exact_out_first=False, wave=None,
                sync_bound_start=False, burst=None):
        snapshot = self._snapshot(router, router_pid)
        require(snapshot is not None, 'shared-solana-unavailable')
        baseline, status = snapshot
        scope = bank.observe_window_scope(self.fixture, baseline)

        def timed_quote(url, token, body=None, **kwargs):
            nonlocal before_quotes
            # Keep the estimate and its checks in the capture, but release
            # the other chains only when the first funded request is ready.
            if before_quotes is not None and (
                    not sync_bound_start or body and body.get('caller') and body.get('recipient')):
                if burst is not None:
                    wait, before_quotes = before_quotes, None
                    return burst.solana(url, token, body, wait, **kwargs)
                before_quotes()
                before_quotes = None
            requested_ms = time.time_ns() // 1_000_000
            start = time.monotonic_ns()
            response = bank.read_http(url, token, body, **kwargs)
            end = time.monotonic_ns()
            received_ms = time.time_ns() // 1_000_000
            response['timing'] = dict(started_ns=start, finished_ns=end, elapsed_ns=end - start,
                                      requested_ms=requested_ms, received_ms=received_ms)
            return response

        # A replacement can reuse the stopped process's listening port, but never its evidence.
        prior_quotes = self._prior_quotes.setdefault((router, router_pid), {})
        grid = bank.quote_grid_rows(self.fixture, baseline, self.native, CATALOG, status=status,
                                    bound_grid=True, profile='solana_joint', router_url=router,
                                    token=self._token, quote_http=timed_quote, forward_elapsed_ns=self.forward_elapsed_ns,
                                    prior_quotes=prior_quotes, startup_native=self._startup_native,
                                    exact_out_first=exact_out_first, wave=wave)
        rows = [_summary(cell) for group in grid.values() for cell in group]
        require(self._snapshot(router, router_pid) is not None, 'shared-solana-lost-after-quotes')
        with self.fixture.lock:
            calls = len(self.fixture.trace)
            require(calls and all(item['error'] is None for item in self.fixture.trace), 'shared-solana-rpc')
        for group in grid.values():
            for cell in group:
                bound = cell['bound']
                quote = bound['response']['body']
                prior_quotes[quote['quoteId']] = (canonical(bound['evidence']['body']['quote']), quote['stateAgeMs'])
        return dict(ready=True, reference=baseline['reference'], view=status['quote_view_id'],
                    graph_version=status['graph_version'], parser_pid=self.pid, router_pid=router_pid, slot=self.fixture.slot,
                    label=self.fixture.label, scope=scope, rpc_calls=calls, rows=rows,
                    elapsed_ns=sum(r['elapsed_ns'] + r['bound']['elapsed_ns'] for r in rows))


@contextmanager
def solana_case(binary, label, root, out, token, *, pause_during_rpc=False):
    require(label in bank.DEFAULT_LABELS, 'shared-solana-label')
    factory = PauseBankRPC if pause_during_rpc else bank.FixedBankRPC
    fixture = factory(label, clmm_window='nearest-three', bank_directory=BANK_DIRECTORY, catalog=CATALOG)
    native = json.loads((BANK_DIRECTORY / (label + '-native-execution.json')).read_text())
    start = time.monotonic_ns()
    bank.verify_saved_execution(fixture.manifest, native, catalog=CATALOG)
    forward_elapsed_ns = time.monotonic_ns() - start
    startup_native = _startup_native(fixture, CATALOG)
    with ExitStack() as stack:
        directory = Path(stack.enter_context(tempfile.TemporaryDirectory(dir=root, prefix='solana-'))).resolve()
        server = fixture.serve()
        stack.callback(server.server_close)
        stack.callback(server.shutdown)
        port = bank.free_port()
        configs = bank.make_configs(fixture, directory, f'http://127.0.0.1:{server.server_port}',
                                    port, bank.free_port(), token)
        path = save_config(directory / 'config', configs['parser'])
        log = stack.enter_context((out / 'chain-parser-rust.log').open('xb'))
        proc = subprocess.Popen([Path(binary).resolve(), '--config', path], cwd=bank.ROOT / 'chain-parser-rust',
                                stdout=log, stderr=subprocess.STDOUT)
        try:
            yield SolanaCase(fixture, native, proc, configs['router']['chains'][0], f'http://127.0.0.1:{port}',
                             token, forward_elapsed_ns, startup_native)
            require(proc.poll() is None, 'shared-solana-parser-exited')
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(8)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()

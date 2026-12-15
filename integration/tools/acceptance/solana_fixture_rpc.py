"""Local finalized-account fixtures shared by the Solana parser process tests."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import threading


def require(ok, message):
    if not ok:
        raise ValueError(message)


def check_single_pool_route(router, result, pool, forward, amount_in, amount_out, *, exact_in=False):
    sell, buy = (pool['token0'], pool['token1']) if forward else (pool['token1'], pool['token0'])
    routes = result['routes']
    if result.get('kind') != ('EXACT_IN' if exact_in else 'EXACT_OUT') or len(routes) != 1:
        raise RuntimeError(f'{router}: expected a single pool route: {routes}')
    route = routes[0]
    # ExactIn serializes AllocatedRoute with a nested, recomputed PathQuote.
    # ExactOut carries the edge list and per-hop amounts on the route itself.
    path = route.get('path', {}) if exact_in else route
    if len(path.get('edges', [])) != 1:
        raise RuntimeError(f'{router}: expected one pool edge: {route}')
    edge = path['edges'][0]
    if (path['tokens'] != [sell, buy]
            or (not exact_in and route['amounts'] != [amount_in, amount_out])
            or path['amount_in'] != amount_in or path['amount_out'] != amount_out
            or route['amount_in'] != amount_in or route['amount_out'] != amount_out
            or edge['pool_id'] != pool['pool_id'] or edge['protocol'] != pool['protocol']
            or edge['zero_for_one'] is not forward or edge['to'] != buy):
        raise RuntimeError(f'{router}: {pool["protocol"]} route mismatch for {sell} to {buy}: {route}')


class SolanaFixtureRPC:
    """Serialize account reads with slot changes and preserve published headers."""

    def __init__(self, required):
        self.required_keys = frozenset(required)
        self.lock = threading.RLock()
        self.headers = {}
        self.reads = self.block_reads = self.confirmed_block_reads = 0
        self.last_fault_read = None

    def block(self, slot):
        with self.lock:
            require(type(slot) is int and (slot == self.head or slot in self.headers),
                    'unknown fixture slot')
            if slot not in self.headers:
                self.headers[slot] = self.make_block(slot)
            return self.headers[slot].copy()

    def advance(self, fault=None, **changes):
        with self.lock:
            # Freeze the old clock before changing the account image.
            self.block(self.head)
            for name, value in changes.items():
                require(name in ('mode', 'enabled', 'layout', 'fees_changed', 'timestamp')
                        and hasattr(self, name), 'unknown fixture change')
            self.__dict__.update(changes)
            self.head += 1
            self.bad = fault
            self.last_fault_read = None

    def require_fault_read(self):
        with self.lock:
            require(self.bad and self.last_fault_read == (self.head, self.bad),
                    f'no corrupted account read for {self.bad} at {self.head}')

    def rpc(self, method, params):
        with self.lock:
            require(isinstance(params, list), 'invalid RPC parameters')
            if method == 'getGenesisHash':
                return 'localnet'
            if method == 'getSlot':
                require(params == [{'commitment': 'confirmed'}], 'invalid head probe')
                return self.head
            require(len(params) == 2 and isinstance(params[1], dict), 'invalid RPC parameters')
            target, options = params
            if method == 'getBlock':
                require(options.get('commitment') in ('confirmed', 'finalized'), 'invalid block commitment')
                header = self.block(target)
                if options['commitment'] == 'finalized':
                    self.block_reads += 1
                else:
                    self.confirmed_block_reads += 1
                return header
            require(method == 'getMultipleAccounts', 'unsupported RPC method')
            require(options.get('commitment') == 'finalized' and options.get('encoding') == 'base64',
                    'expected finalized base64 accounts')
            floor = options.get('minContextSlot', 0)
            require(type(floor) is int and 0 <= floor <= self.head, 'invalid account slot floor')
            require(isinstance(target, list) and len(target) == len(self.required_keys)
                    and all(isinstance(key, str) for key in target)
                    and set(target) == self.required_keys, 'account source set differs')
            accounts = self.accounts()
            values = [accounts[key] for key in target]
            if self.bad:
                # Compare with the clean image of this same slot, never the prior
                # slot, whose Clock would count as a mutation even without a fault.
                fault = self.bad
                self.bad = None
                try:
                    clean = self.accounts()
                finally:
                    self.bad = fault
                require(any(accounts[key] != clean[key] for key in target), 'unchanged fault response')
                self.last_fault_read = (self.head, fault)
            self.reads += 1
            return {'context': {'slot': self.head}, 'value': values}

    def provider(self):
        chain = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                query = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                response = {'jsonrpc': '2.0', 'id': query['id']}
                try:
                    response['result'] = chain.rpc(query['method'], query['params'])
                except (ValueError, KeyError, TypeError) as exc:
                    response['error'] = {'code': -32000, 'message': str(exc)}
                data = json.dumps(response).encode()
                self.send_response(200)
                self.send_header('Content-Type', 'application/json')
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                try:
                    self.wfile.write(data)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        return server

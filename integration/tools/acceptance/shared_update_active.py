"""Drive two independent archived chains while quotes continue on a shared Router."""
from concurrent.futures import ThreadPoolExecutor
import threading
import time

from avalanche_follow_quotes import verify_fills
import base_active_follow as base
import base_active_quotes as slip
from base_active_word_archive import WordArchive
import bsc_recent_follow as bsc
import bsc_recent_quotes as pancake
from bsc_recent_rpc import RecentRPC
from grid_parity import require
from r01_public_catalog_evm_process import read_http
from shared_evm_replay import timed_quote


BASE, BSC = base.CASE.chain, bsc.CASE.chain


def _requests(key, snapshot, *, exact_out_first=False):
    if key == BSC:
        requests = [request for _, request in pancake._requests()]
    else:
        pool, = snapshot['pools']
        fee = slip._fee(pool['slipstream_context'])
        requests = [request for name, _, request in slip._requests(pool, fee, cross_words=True) if name == 'multi']
    if exact_out_first:
        requests.sort(key=lambda request: request['kind'] != 'EXACT_OUT')
    return requests


def wave_requests(requests, wave=None):
    if wave is None:
        return requests
    require(type(wave) is int and 0 <= wave < (1 << 160) - 0xbeef, 'ACTIVE_WAVE')
    # Match grid_check on the fixed chains. The recipient binds the quote
    # to this wave without changing any input to the pool math.
    return [dict(request, recipient=f'0x{0xbeef + wave:040x}') for request in requests]


def _fills(key, snapshot, requests):
    pool, = snapshot['pools']
    if key == BSC:
        return [pancake._fill(pancake._pool(snapshot), request) for request in requests]
    fee = slip._fee(pool['slipstream_context'])
    result = []
    for request in requests:
        zero = request['sellToken'] == pool['token0']
        exact_in = request['kind'] == 'EXACT_IN'
        amount = int(request['sellAmount' if exact_in else 'buyAmount'])
        trade = slip.compute(pool, fee, zero, exact_in, amount)
        require(trade['steps'][-1]['target_tick'] // (256 * base.ACTIVE.spacing) == (-9 if zero else -7),
                'ACTIVE_CROSS_WORD')
        result.append((trade['paid'], trade['delivered']))
    return result


def verify_rows(rows, snapshots, views, requests, fills):
    # During a switch the four responses can legitimately belong to two views.
    indices = []
    for i, (row, request) in enumerate(zip(rows, requests, strict=True)):
        ref = row['reference']
        index, = [j for j, s in enumerate(snapshots) if s['reference'] == ref]
        pool, = snapshots[index]['pools']
        zero = request['sellToken'] == pool['token0']
        require(row['request'] == request and row['zero_for_one'] == zero
                and row['quote']['quoteViewId'] == row['view'] == views[index], 'ACTIVE_VIEW')
        verify_fills(ref, [(pool, zero)], request, row['quote'], [fills[index][i]])
        indices.append(index)
    require(indices == sorted(indices), 'ACTIVE_VIEW_REGRESSION')
    return indices


class Active:
    def __init__(self, stack, args):
        require(args.word_sha256 and args.bsc_sha256, 'ACTIVE_OFFLINE_DIGEST')
        self.bsc = RecentRPC(args.bsc_archive, args.bsc_sha256, window=True)
        self.recorded, blocks, self.logs = base.inputs(args.base_directory)
        self.words = WordArchive(args.word_archive, args.word_sha256, self.recorded)
        self.blocks = {BASE: blocks, BSC: self.bsc.blocks}
        self.index = 0
        self.primary = None
        self.snapshots = {k: [] for k in self.blocks}
        self.views = {k: [] for k in self.blocks}
        self.units = {k: [] for k in self.blocks}
        self.observations = {k: [] for k in self.blocks}
        self.requests = {}
        self.exact_out_first = args.exact_out_first
        self.missed = threading.Event()
        urls = [base.proxy(stack, source, lambda: blocks[self.index]['number_or_slot'], self.recorded[source],
                           offline=True, offline_miss=self.missed, allowed_methods=base.READ_ONLY_METHODS,
                           supplement=self.words) for source in (*base.RPC, base.PROOF)]
        chain = dict(key=BASE, owner_service='chain-parser-go', assignment_version=1,
                     genesis_hash=base.CASE.genesis, confirmation_tag='finalized', auto_reorg_window=8,
                     rpc_urls=urls[:2], pools=[base.static_pool(cross_words=True)], slipstream_journal=True,
                     slipstream_state_proof=True, proof_rpc_url=urls[2], proof_rpc_storage_batch_size=256,
                     block_integrity='known-evm-native-commitments-v2', receipts_mode='bulk-auto',
                     native_proof=dict(max_bytes=64 << 20, max_headers=128, max_window_blocks=8,
                                       max_transactions=4096, max_lookahead=32),
                     rpc_retry=dict(max_attempts=2, base_backoff_ms=300, max_backoff_ms=1000, attempt_timeout_ms=9000))
        self.chains = [chain, bsc.parser_chain(self.bsc.serve(stack))]

    def advance(self):
        require(all(len(s) == self.index + 1 for s in self.snapshots.values()), 'ACTIVE_UNOBSERVED')
        self.bsc.advance()
        self.index += 1

    def _wait(self, key, parser, router, token, alive):
        prefix = '/internal/chains/' + key
        block = self.blocks[key][self.index]
        deadline = time.monotonic() + 90
        while True:
            if alive is not None:
                alive()
            require(not self.missed.is_set() and not self.bsc.missed.is_set(), 'ACTIVE_MISSING_RPC:' + key)
            state = read_http(router + prefix + '/status', token)
            if state['status'] == 200 and state['body']['ready'] and state['body']['snapshot_ref']['block'] == block:
                break
            require(time.monotonic() < deadline, 'ACTIVE_TIMEOUT:' + key + str(state)[:300])
            time.sleep(.05)
        status = state['body']
        response = read_http(parser + prefix + '/baseline', token)
        snapshot = response['body']
        require(response['status'] == 200 and snapshot['reference'] == status['snapshot_ref']
                and status['scope_pool_count'] == 1 and status['quote_view_id']
                and status['quote_view_id'] not in self.views[key], 'ACTIVE_OWNER_VIEW')
        if key == BASE:
            base.central_word(snapshot)
            state = base.slipstream_pool(snapshot, base.ACTIVE)
            require(not state['derived'], 'ACTIVE_DERIVED')
        else:
            bsc.validate_snapshot(snapshot, block)
        if self.index:
            previous = self.snapshots[key][-1]['reference']
            journal = read_http(parser + prefix + '/journal?after=' + str(previous['journal_seq']), token)
            require(journal['status'] == 200 and len(journal['body']) == 1, 'ACTIVE_JOURNAL')
            unit, = journal['body']
            if key == BASE:
                base.verify_follow(previous, snapshot, journal, [self.recorded[s] for s in base.RPC], base.ACTIVE)
                base.verify_logs(self.logs, unit)
            self.units[key].append(unit)
        else:
            self.requests[key] = _requests(key, snapshot, exact_out_first=self.exact_out_first)
        self.snapshots[key].append(snapshot)
        self.views[key].append(status['quote_view_id'])

    def wait(self, parser, router, token, alive=None):
        require(self.primary is None or self.primary == router, 'ACTIVE_PRIMARY_CHANGED')
        self.primary = router
        with ThreadPoolExecutor(max_workers=2) as workers:
            list(workers.map(lambda k: self._wait(k, parser, router, token, alive), self.blocks))

    def observe(self, key, router, token, before_quotes, wave=None, *, burst=None):
        requests = wave_requests(self.requests[key], wave)
        rows = []
        views = self.views[key]
        if router != self.primary:
            # A rebuilt Router may assign a different graph version at the same block.
            reply = read_http(router + '/internal/chains/' + key + '/status', token)
            require(reply['status'] == 200 and reply['body']['ready']
                    and reply['body']['snapshot_ref'] == self.snapshots[key][self.index]['reference'],
                    'ACTIVE_REPLICA_STATE')
            views = [None] * len(self.blocks[key])
            views[self.index] = reply['body']['quote_view_id']
        if before_quotes and burst is None:
            before_quotes()
        for request in requests:
            reply, timing = timed_quote(router, token, request, burst=burst, wait=before_quotes)
            burst = None
            require(reply['status'] == 200, f'ACTIVE_QUOTE:{key}:{str(reply)[:160]}')
            quote = reply['body']
            zero = request['sellToken'] == self.snapshots[key][0]['pools'][0]['token0']
            rows.append(dict(reference=quote['snapshotRef'], view=quote['quoteViewId'], request=request,
                             quote=quote, kind=request['kind'], zero_for_one=zero, quote_id=quote['quoteId'],
                             request_hash=quote['requestHash'], plan_hash=quote['planHash'], **timing))
        self.observations[key].append((rows, views, wave))
        return dict(ready=True, reference=rows[-1]['reference'], view=rows[-1]['view'], rows=rows)

    def finish(self):
        require(not self.missed.is_set(), 'ACTIVE_BASE_MISSING')
        complete = {}
        for key, snapshots in self.snapshots.items():
            require(len(snapshots) == 3 and len(self.units[key]) == 2, 'ACTIVE_WINDOW')
            requests = self.requests[key]
            fills = [_fills(key, snapshot, requests) for snapshot in snapshots]
            complete[key] = {}
            for rows, views, wave in self.observations[key]:
                indices = verify_rows(rows, snapshots, views, wave_requests(requests, wave), fills)
                if views is self.views[key] and len(set(indices)) == 1:
                    complete[key][indices[0]] = dict(snapshot=snapshots[indices[0]], rows=rows)
            require(set(complete[key]) == {0, 1, 2}, 'ACTIVE_STABLE_COVERAGE:' + key)
        changes = []
        for i, unit in enumerate(self.units[BSC], 1):
            before, after = complete[BSC][i - 1], complete[BSC][i]
            ref = after['snapshot']['reference']
            block = ref['block']
            change = pancake.transition(before, after, self.bsc.receipts(block))
            facts = unit['normalized_facts']
            projected, = facts['blocks']
            trades, syncs = bsc._events(block, change['swaps'])
            last = before['snapshot']['reference']
            require(ref == dict(last, block=block, journal_seq=last['journal_seq'] + 1)
                    and unit['kind'] == 'BLOCK_COMMIT' and unit['reference'] == ref
                    and unit['pools'] == after['snapshot']['pools'] and facts['schema_version'] == 1
                    and not facts['reverted_blocks'] and projected['block'] == block
                    and facts['decoder_version'] == 'evm-v2-swap/2' + ('+pair-liquidity/1' if syncs else '')
                    and projected['swaps'] == trades and projected.get('liquidity', []) == syncs, 'ACTIVE_BSC_FACTS')
            changes.append(change)
        require(changes[0]['changed'] and changes[0]['swaps'], 'ACTIVE_BSC_SWAP')
        return dict(snapshots=self.snapshots, views=self.views, units=self.units, transitions=changes,
                    bsc_sha256=self.bsc.finish(), word_sha256=self.words.finish(), base_sha256=base.RPC_SHA)

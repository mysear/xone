"""Measure unaffected fixture quotes while two Kafka replicas observe an owner change."""
from copy import deepcopy
from functools import lru_cache
import hashlib
import json
import time

from configuration import ROOT
from grid_parity import require
from r01_public_catalog_solana_process import read_http
from smoke import fixture_quote_request


ROUTERS = ('router1', 'router2')
PATHS = {'EXACT_IN': '/v1/quote', 'EXACT_OUT': '/v1/quote-exact-out'}
INTERVAL_NS = 250_000_000


@lru_cache(maxsize=2)
def fixture(chain):
    # ExactOut validates both token addresses and the complete swap state.
    # Keep these synthetic banks separate from the normal label-only smoke.
    test = ROOT / 'integration/test'
    if chain == 'solana:localnet':
        pool = json.loads((test / 'solana/raydium-base.json').read_text())['pool']
        return [pool], (pool['token0'], pool['token1'])
    require(chain == 'evm:31337', 'TAKEOVER_FIXTURE_CHAIN')
    grid = json.loads((test / 'contracts/v2-exact-out.json').read_text())['grid']
    return grid['pools'], tuple(grid['paths'][0])


def prepare_fixture(chain, directory):
    path = directory / (chain.replace(':', '-') + '.json')
    sample = json.loads(path.read_text())
    ref = sample['reference']
    block = ref['block']
    # V2's bank clock is in whole seconds and must match block time exactly.
    block['timestamp_ms'] -= block['timestamp_ms'] % 1000
    sample['pools'] = pools = deepcopy(fixture(chain)[0])
    for pool in pools:
        if chain == 'solana:localnet':
            pool['raydium_cpmm'].update(bank_slot=block['number_or_slot'],
                                       bank_unix_timestamp=block['timestamp_ms'] // 1000)
        else:
            pool['v2']['swap'].update(bank_block_number=block['number_or_slot'], bank_block_hash=block['hash'],
                                      bank_unix_timestamp=block['timestamp_ms'] // 1000)
    for key, field in [('scope_hash', 'pool_id'), ('adapter_set_hash', 'adapter_version')]:
        values = sorted({pool[field] for pool in pools})
        ref[key] = hashlib.sha256(json.dumps(values, separators=(',', ':')).encode()).hexdigest()
    sample['source'] = 'SYNTHETIC_KAFKA_TAKEOVER_FIXTURE'
    path.write_text(json.dumps(sample))


def request_for(chain, buy, kind, number):
    body = fixture_quote_request(chain, buy)
    body['sellToken'], body['buyToken'] = fixture(chain)[1]
    body.update(kind=kind, slippageBps=51 + number)
    if kind == 'EXACT_OUT':
        del body['sellAmount']
        body.update(buyAmount='9000', maxSellAmount='20000')
    return body


def checked_amounts(request, result, view):
    require(result['chainKey'] == request['chainKey'] == view['snapshot_ref']['block']['chain_key']
            and result['kind'] == request['kind'] and result['refund'] == '0'
            and result['snapshotRef'] == view['snapshot_ref']
            and result['quoteViewId'] == view['quote_view_id']
            and result['graphVersion'] == view['graph_version']
            and result['onlineGeneration'] == view['snapshot_ref']['online_generation'],
            'TAKEOVER_PEER_VIEW')
    sold, bought = result['consumedIn'], result['grossBuyAmount']
    require(int(sold) > 0 and int(bought) > 0, 'TAKEOVER_PEER_AMOUNT')
    if request['kind'] == 'EXACT_IN':
        require(sold == request['sellAmount'], 'TAKEOVER_PEER_INPUT')
    else:
        require(sold == result['requiredSellAmount'] and int(sold) <= int(request['maxSellAmount'])
                and result['buyAmount'] == request['buyAmount'] and int(bought) >= int(request['buyAmount']),
                'TAKEOVER_PEER_OUTPUT')
    return sold, bought


def promoted(old, new):
    require(new['block']['chain_key'] == old['block']['chain_key']
            and new['owner_service'] == old['owner_service']
            and new['owner_assignment_version'] == old['owner_assignment_version']
            and new['canonical_epoch'] == old['canonical_epoch']
            and new['writer_epoch'] > old['writer_epoch']
            and new['journal_seq'] > old['journal_seq']
            and new['online_generation'] > old['online_generation'], 'TAKEOVER_WRITER')


def exercise(target, peer, buy, old, baseline, processes, base, token, current, trigger):
    routers = {alias: processes[alias] for alias in ROUTERS}
    expected = {}
    ids, hashes = set(), set()
    promoted_refs = {}

    def target_status():
        statuses = {}
        for alias in ROUTERS:
            code, state = current(alias, target)
            if code == 503:
                require(state['error'] == 'CHAIN_NOT_READY', 'TAKEOVER_TARGET_ERROR')
                statuses[alias] = None
                continue
            require(code == 200 and state['chain_key'] == target, 'TAKEOVER_TARGET_STATUS')
            ref = state['snapshot_ref']
            if ref != old:
                promoted(old, ref)
                promoted_refs.setdefault(alias, ref)
            require(alias not in promoted_refs or promoted_refs[alias] == ref, 'TAKEOVER_REWIND')
            statuses[alias] = ref if state['ready'] else None
        return statuses

    def batch(index):
        started = time.monotonic_ns()
        before = target_status()
        rows = []
        for pos, (alias, proc) in enumerate(routers.items()):
            require(proc.poll() is None, 'TAKEOVER_ROUTER_EXIT')
            for kind, path in PATHS.items():
                request = request_for(peer, buy, kind, 2 * index + pos)
                sent = time.monotonic_ns()
                reply = read_http(base(alias) + path, token, request, capture_request_id=True)
                finished = time.monotonic_ns()
                code = reply.get('body', {}).get('error', 'NO_ERROR_CODE')
                require(reply['http_status'] == 200, f'TAKEOVER_PEER_HTTP:{alias}:{kind}:{reply["http_status"]}:{code}')
                result = reply['body']
                amounts = checked_amounts(request, result, baseline[alias])
                require(amounts == expected.setdefault(kind, amounts), 'TAKEOVER_PEER_DRIFT')
                require(reply['request_id'] not in ids and result['requestHash'] not in hashes,
                        'TAKEOVER_REUSED_REQUEST')
                ids.add(reply['request_id'])
                hashes.add(result['requestHash'])
                keys = ('chainKey', 'kind', 'quoteId', 'requestHash', 'snapshotRef', 'quoteViewId',
                        'graphVersion', 'onlineGeneration', 'consumedIn', 'grossBuyAmount', 'refund')
                if kind == 'EXACT_OUT':
                    keys += ('requiredSellAmount', 'buyAmount')
                rows.append(dict(alias=alias, pid=proc.pid, request_id=reply['request_id'],
                                 started_ns=sent, finished_ns=finished, request=request,
                                 result={key: result[key] for key in keys}))
            require(proc.poll() is None, 'TAKEOVER_ROUTER_EXIT')
        after = target_status()
        return dict(before=before, after=after, started_ns=started, finished_ns=time.monotonic_ns(),
                    rows=rows, old_on_both=all(before[a] == after[a] == old for a in ROUTERS))

    initial = batch(0)
    require(initial['old_on_both'], 'TAKEOVER_PREMATURE')
    started = time.monotonic_ns()
    trigger()
    sent = time.monotonic_ns()
    batches = []
    while True:
        require(time.monotonic_ns() - sent < 40_000_000_000, 'TAKEOVER_TIMEOUT')
        item = batch(len(batches) + 1)
        batches.append(item)
        # Previous observations guard against regression, not readiness.
        # Both replicas must still advertise the new snapshot after this batch.
        after = item['after']
        if all(after[alias] is not None and after[alias] != old for alias in ROUTERS):
            require(after['router1'] == after['router2'], 'TAKEOVER_DIVERGED')
            break
        time.sleep(max(0, item['started_ns'] + INTERVAL_NS - time.monotonic_ns()) / 1e9)
    require(sum(b['old_on_both'] for b in batches) >= 2, 'TAKEOVER_LOAD_MISSED')
    return dict(target=target, peer=peer, initial=initial, trigger_ns=started, triggered_ns=sent,
                batches=batches, promoted=after['router1'])

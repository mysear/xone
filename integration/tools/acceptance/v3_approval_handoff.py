#!/usr/bin/env python3
"""Check the controlled Ethereum V3 approval, requote and settlement sequence."""
import argparse
from pathlib import Path
import re

from grid_parity import read, require
from v3_execution_handoff import CALLER, KINDS, ROUTER, TOKENS

# ApprovedToken.allowance[CALLER][ROUTER], keccak(ROUTER || keccak(CALLER || uint256(1))).
ALLOWANCE_SLOT = '0x853efc392a14b2627ecd33eebf46a6a7ef8e98537319a07da5a049664f5bb60f'
MINED = 'hash blockHash blockNumber parentHash feeWei gasUsed effectiveGasPrice nonce status'


def fields(record, names):
    # No extra fields, including signed transaction bytes, in this summary.
    require(type(record) is dict and record.keys() == set(names.split()), 'unexpected evidence fields')


def number(value):
    require(isinstance(value, str) and re.fullmatch(r'0|[1-9][0-9]{0,19}', value)
            and int(value) < 2**64, 'invalid unsigned decimal')
    return int(value)


def digest(value, prefix='0x'):
    require(isinstance(value, str) and re.fullmatch(prefix + '[0-9a-f]{64}', value)
            and int(value[len(prefix):], 16), 'invalid digest')


def verify_call(step, sell, limit, reset):
    anchor, approval, grant = (step[key] for key in ('anchor', 'approval', 'grant'))
    require(step['buildError'] == 'SIMULATION_FAILED', 'unexpected initial build')
    fields(anchor, 'quoteId blockHash blockNumber')
    fields(approval, 'action chainKey owner token spender amount requiredInput observedAllowance quoteId '
           'quoteBlockHash preparationHash bindingHash executionAdapterVersion blockHash blockNumber '
           'expiresAtMs transaction signed submitted')
    fields(grant, MINED)
    digest(anchor['blockHash'])
    digest(approval['preparationHash'], '')
    digest(approval['bindingHash'], '')
    require(approval['chainKey'] == 'evm:1' and approval['action'] == ('RESET' if reset else 'APPROVE')
            and approval['executionAdapterVersion'] == 'uniswap-v3-swap-router/2'
            and approval['signed'] is False and approval['submitted'] is False
            and approval['owner'] == CALLER and approval['spender'] == ROUTER and approval['token'] == sell
            and approval['observedAllowance'] == ('1' if reset else '0') and approval['quoteId'] == anchor['quoteId']
            and approval['blockHash'] == approval['quoteBlockHash'] == anchor['blockHash']
            and approval['blockNumber'] == anchor['blockNumber']
            and type(approval['expiresAtMs']) is int and 0 < approval['expiresAtMs'] < 2**53
            and approval['expiresAtMs'] % 1000 == 0, 'approval identity')
    amount = 0 if reset else limit
    data = f'0x095ea7b3{int(ROUTER, 16):064x}{amount:064x}'
    require(approval['amount'] == str(amount) and approval['requiredInput'] == str(limit) and
            approval['transaction'] == {'chainId': '0x1', 'from': CALLER, 'to': sell, 'value': '0x0',
                                        'data': data}, 'approval calldata or limit')


def verify_row(row, resets=False):
    fields(row, 'mode sellToken buyToken approval buildError anchor grant swap publicTransactionsSubmitted'
           + (' reset' if resets else ''))
    mode, sell, buy = row['mode'], row['sellToken'], row['buyToken']
    require(mode in KINDS and (sell, buy) in (TOKENS, TOKENS[::-1]) and row['publicTransactionsSubmitted'] is False,
            'unsupported scope')
    anchor, grant, swap = (row[key] for key in ('anchor', 'grant', 'swap'))
    fields(swap, MINED + ' quoteId quoteBlockHash quoteBlockNumber spent received unusedInput allowanceAfter')
    out = mode == 'EXACT_OUT'
    # Same 3000-tier pool, one million atoms and 50 bps slippage as the six-chain grid.
    spent, received = (1003012, 1000000) if out else (1000000, 996999)
    limit = (spent * 10050 + 9999) // 10000 if out else spent
    verify_call(row, sell, limit, False)
    quotes, mined = [anchor, swap], [grant, swap]
    if resets:
        reset = row['reset']
        fields(reset, 'anchor approval buildError grant')
        verify_call(reset, sell, limit, True)
        require(all(anchor[k] == reset['grant'][k] for k in ('blockNumber', 'blockHash'))
                and all(row['approval'][k] != reset['approval'][k] for k in ('bindingHash', 'preparationHash')),
                'missing fresh grant quote')
        quotes.insert(0, reset['anchor'])
        mined.insert(0, reset['grant'])
    for quote in quotes:
        digest(quote['quoteId'], 'xo-' if out else '')
    require(len({q['quoteId'] for q in quotes}) == len(quotes) and swap['quoteBlockHash'] == grant['blockHash']
            and swap['quoteBlockNumber'] == grant['blockNumber'], 'stale swap quote')
    require(number(quotes[0]['blockNumber']) > 0 and all(number(b['nonce']) == number(a['nonce']) + 1
            for a, b in zip(mined, mined[1:])),
            'incorrect payer nonce')
    hashes = {quotes[0]['blockHash']}
    for parent, item in zip([quotes[0], *mined], mined):
        digest(item['blockHash'])
        digest(item['hash'])
        hashes.update((item['blockHash'], item['hash']))
        require(item['status'] == 'SUCCESS' and item['parentHash'] == parent['blockHash']
                and number(item['blockNumber']) == number(parent['blockNumber']) + 1, 'broken block sequence')
        gas, price = number(item['gasUsed']), number(item['effectiveGasPrice'])
        require(21000 <= gas <= 30000000 and price > 0 and number(item['feeWei']) == gas * price, 'execution fee')
    require(len(hashes) == 1 + 2 * len(mined), 'repeated transaction or block hash')
    require(swap['spent'] == str(spent) and swap['received'] == str(received)
            and swap['unusedInput'] == swap['allowanceAfter'] == str(limit - spent), 'swap amounts or allowance')
    return mode, sell


def payer_balance(bundle, quote_block, transaction):
    fixture, ctx = bundle['fixture'], bundle['transaction_context']
    anchor, env = fixture['state_anchor'], fixture['execution_environment']
    require(anchor['chain_key'] == 'evm:1' and ctx['chain_id'] == env['chain_id'] == 1
            and anchor['block_hash'] == quote_block['blockHash'] == env['parent_hash']
            and str(anchor['block_number']) == quote_block['blockNumber']
            and str(env['block_number']) == transaction['blockNumber']
            and bundle['v3_executor']['target'] == ROUTER, 'wrong captured anchor or executor')
    owners = [account for account in fixture['accounts'] if account['address'] == CALLER]
    require(len(owners) == 1 and owners[0]['exists'] is True and owners[0]['code'] == '0x'
            and str(owners[0]['nonce']) == str(ctx['nonce']) == transaction['nonce'], 'captured payer nonce')
    balance = owners[0]['balance']
    require(isinstance(balance, str) and re.fullmatch(r'[1-9][0-9]{0,77}', balance)
            and int(balance) < 2**256, 'invalid captured payer balance')
    return int(balance)


def allowance(bundle, token, expected):
    tokens = [a for a in bundle['fixture']['accounts'] if a['address'] == token]
    require(len(tokens) == 1 and tokens[0]['exists'] is True, 'missing captured sell token')
    words = [entry['value'] for entry in tokens[0]['storage'] if entry['slot'] == ALLOWANCE_SLOT]
    require(words == [f'0x{expected:064x}'], 'captured allowance')


def verify(rows, directory, resets=False):
    require(type(rows) is list and len(rows) == 4, 'expected four approval flows')
    require({verify_row(row, resets) for row in rows} == {(mode, token) for mode in KINDS for token in TOKENS},
            'missing approval direction or mode')
    # Every branch rewinds to the same initial ledger.
    starts = [row['reset'] if resets else row for row in rows]
    origins = {(r['anchor']['blockHash'], r['anchor']['blockNumber'], r['grant']['nonce']) for r in starts}
    require(len(origins) == 1, 'mixed starting ledger or payer nonce')
    mined = [row[key] for row in rows for key in ('grant', 'swap')]
    if resets:
        # On the two branches for the same token, approve(router, 0) is
        # identical down to nonce and gas. Only that shared prefix may repeat.
        for token in TOKENS:
            first, second = [r['reset']['grant'] for r in rows if r['sellToken'] == token]
            require(first == second, 'inconsistent reset prefix')
            mined.append(first)
    transactions = {item['hash'] for item in mined}
    blocks = {item['blockHash'] for item in mined}
    require(len(transactions) == len(blocks) == len(mined)
            and transactions.isdisjoint(blocks), 'reused transaction or block across approval flows')
    initial, _ = read(directory / 'bundle.json')
    totals = []
    for row in rows:
        sell, swap = row['sellToken'], row['swap']
        branch = directory / (row['mode'] + '-' + sell)
        steps = [(row, branch, swap)]
        if resets:
            steps.insert(0, (row['reset'], branch / 'reset', row['grant']))
        start = payer_balance(initial, steps[0][0]['anchor'], steps[0][0]['grant'])
        allowance(initial, sell, int(resets))
        before = start
        for step, path, following in steps:
            refreshed, _ = read(path / 'bundle.json')
            grant = step['grant']
            after = payer_balance(refreshed, grant, following)
            allowance(refreshed, sell, number(step['approval']['amount']))
            anchor = refreshed['fixture']['state_anchor']
            require(anchor['parent_hash'] == grant['parentHash']
                    and anchor['genesis_hash'] == initial['fixture']['state_anchor']['genesis_hash'],
                    'unrelated refreshed ledger')
            # The test wallet grants with a 1 gwei tip and a 2 gwei cap.
            price = min(number(anchor['base_fee_per_gas']) + 10**9, 2 * 10**9)
            require(before - after == number(grant['feeWei']) and number(grant['effectiveGasPrice']) == price
                    and number(grant['gasUsed']) <= 100000, 'captured approval fee')
            before = after
        context = refreshed['transaction_context']
        require(swap['effectiveGasPrice'] == context['gas_price']
                and number(swap['gasUsed']) <= context['gas_limit'], 'captured swap gas terms')
        approval_fee = sum(number(step['grant']['feeWei']) for step, _, _ in steps)
        swap_fee = number(swap['feeWei'])
        total = start - after + number(swap['gasUsed']) * number(context['gas_price'])
        require(approval_fee + swap_fee == total, 'total execution fees')
        totals.append((row['mode'], sell, approval_fee, swap_fee, total))
    return totals


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('grants', type=Path)
    parser.add_argument('--resets', type=Path)
    args = parser.parse_args()
    for grants, reset in [(args.grants, False), (args.resets, True)]:
        if grants is None:
            continue
        for mode, token, approval, swap, total in verify(read(grants)[0], grants.parent, reset):
            print(f'{mode} {token} reset={reset} approvalWei={approval} swapWei={swap} totalWei={total}')
        print(f'Verified 4 controlled Ethereum V3 approval and swap flows (reset={reset}).')

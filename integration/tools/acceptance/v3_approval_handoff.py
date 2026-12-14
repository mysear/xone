#!/usr/bin/env python3
"""Check the controlled Ethereum V3 approval, requote and settlement sequence."""
import argparse
from pathlib import Path
import re

from grid_parity import read, require
from v3_execution_handoff import CALLER, KINDS, ROUTER, TOKENS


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


def verify_row(row):
    fields(row, 'mode sellToken buyToken approval buildError anchor grant swap publicTransactionsSubmitted')
    mode, sell, buy = row['mode'], row['sellToken'], row['buyToken']
    require(mode in KINDS and (sell, buy) in (TOKENS, TOKENS[::-1]) and row['publicTransactionsSubmitted'] is False
            and row['buildError'] == 'SIMULATION_FAILED', 'unsupported scope or initial build')
    anchor, approval, grant, swap = (row[key] for key in ('anchor', 'approval', 'grant', 'swap'))
    fields(anchor, 'quoteId blockHash blockNumber')
    fields(approval, 'action chainKey owner token spender amount requiredInput observedAllowance quoteId '
           'quoteBlockHash preparationHash bindingHash executionAdapterVersion blockHash blockNumber '
           'expiresAtMs transaction signed submitted')
    mined = 'hash blockHash blockNumber parentHash feeWei gasUsed effectiveGasPrice nonce status'
    fields(grant, mined)
    fields(swap, mined + ' quoteId quoteBlockHash quoteBlockNumber spent received unusedInput allowanceAfter')

    out = mode == 'EXACT_OUT'
    for quote in (anchor, swap):
        digest(quote['quoteId'], 'xo-' if out else '')
    digest(anchor['blockHash'])
    digest(approval['preparationHash'], '')
    digest(approval['bindingHash'], '')
    require(approval['chainKey'] == 'evm:1' and approval['action'] == 'APPROVE'
            and approval['executionAdapterVersion'] == 'uniswap-v3-swap-router/2'
            and approval['signed'] is False and approval['submitted'] is False
            and approval['owner'] == CALLER and approval['spender'] == ROUTER and approval['token'] == sell
            and approval['observedAllowance'] == '0' and approval['quoteId'] == anchor['quoteId']
            and approval['blockHash'] == approval['quoteBlockHash'] == anchor['blockHash']
            and approval['blockNumber'] == anchor['blockNumber']
            and type(approval['expiresAtMs']) is int and 0 < approval['expiresAtMs'] < 2**53
            and approval['expiresAtMs'] % 1000 == 0, 'approval identity')
    # Same 3000-tier pool, one million atoms and 50 bps slippage as the six-chain grid.
    spent, received = (1003012, 1000000) if out else (1000000, 996999)
    limit = (spent * 10050 + 9999) // 10000 if out else spent
    data = f'0x095ea7b3{int(ROUTER, 16):064x}{limit:064x}'
    require(approval['amount'] == approval['requiredInput'] == str(limit) and
            approval['transaction'] == {'chainId': '0x1', 'from': CALLER, 'to': sell, 'value': '0x0',
                                        'data': data}, 'approval calldata or limit')
    require(swap['quoteId'] != anchor['quoteId'] and swap['quoteBlockHash'] == grant['blockHash']
            and swap['quoteBlockNumber'] == grant['blockNumber'], 'stale swap quote')
    require(number(anchor['blockNumber']) > 0 and number(swap['nonce']) == number(grant['nonce']) + 1,
            'incorrect payer nonce')
    hashes = {anchor['blockHash']}
    for parent, item in ((anchor, grant), (grant, swap)):
        digest(item['blockHash'])
        digest(item['hash'])
        hashes.update((item['blockHash'], item['hash']))
        require(item['status'] == 'SUCCESS' and item['parentHash'] == parent['blockHash']
                and number(item['blockNumber']) == number(parent['blockNumber']) + 1, 'broken block sequence')
        gas, price = number(item['gasUsed']), number(item['effectiveGasPrice'])
        require(21000 <= gas <= 30000000 and price > 0 and number(item['feeWei']) == gas * price, 'execution fee')
    require(len(hashes) == 5, 'repeated transaction or block hash')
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


def verify(rows, directory):
    require(type(rows) is list and len(rows) == 4, 'expected four approval flows')
    require({verify_row(row) for row in rows} == {(mode, token) for mode in KINDS for token in TOKENS},
            'missing approval direction or mode')
    # Every branch rewinds to the same unapproved ledger. After the fork,
    # even the grants differ by token address or exact input limit.
    origins = {(r['anchor']['blockHash'], r['anchor']['blockNumber'], r['grant']['nonce']) for r in rows}
    require(len(origins) == 1, 'mixed starting ledger or payer nonce')
    mined = [row[key] for row in rows for key in ('grant', 'swap')]
    transactions = {item['hash'] for item in mined}
    blocks = {item['blockHash'] for item in mined}
    require(len(transactions) == len(blocks) == len(mined)
            and transactions.isdisjoint(blocks), 'reused transaction or block across approval flows')
    initial, _ = read(directory / 'bundle.json')
    for row in rows:
        refreshed, _ = read(directory / (row['mode'] + '-' + row['sellToken']) / 'bundle.json')
        grant, swap = row['grant'], row['swap']
        before = payer_balance(initial, row['anchor'], grant)
        after = payer_balance(refreshed, grant, swap)
        anchor = refreshed['fixture']['state_anchor']
        require(anchor['parent_hash'] == grant['parentHash']
                and anchor['genesis_hash'] == initial['fixture']['state_anchor']['genesis_hash'],
                'unrelated refreshed ledger')
        # The test wallet grants with a 1 gwei tip and a 2 gwei cap.
        price = min(number(anchor['base_fee_per_gas']) + 10**9, 2 * 10**9)
        require(before - after == number(grant['feeWei']) and number(grant['effectiveGasPrice']) == price
                and number(grant['gasUsed']) <= 100000, 'captured approval fee')
        context = refreshed['transaction_context']
        require(swap['effectiveGasPrice'] == context['gas_price']
                and number(swap['gasUsed']) <= context['gas_limit'], 'captured swap gas terms')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('grants', type=Path)
    grants = parser.parse_args().grants
    verify(read(grants)[0], grants.parent)
    print('Verified 4 controlled Ethereum V3 approval and swap flows.')

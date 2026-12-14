#!/usr/bin/env python3
"""Check the controlled Ethereum or local 31337 V3 approval, requote and settlement sequence."""
import argparse
from hashlib import sha256
from pathlib import Path
import re

from grid_parity import read, require
from v3_execution_handoff import CALLER, KINDS, ROUTER, TOKENS

# ApprovedToken.allowance[CALLER][ROUTER], keccak(ROUTER || keccak(CALLER || uint256(1))).
ALLOWANCE_SLOT = '0x853efc392a14b2627ecd33eebf46a6a7ef8e98537319a07da5a049664f5bb60f'
APPROVED_TOKEN_SHA = '8f328b9e8d860545d5e654a44619de590fabe9ef520e20603fa0ce856b842692'
USDC = '0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48'
WETH = '0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2'
LOGIC = '0x43506849d7c04f9138d1a2050bbf3a0c054402dd'
POINTER = '0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3'
# Ethereum 26511767. The local state uses the same runtime bytes, not the
# mainnet balances. Pin both proxy and implementation on every recapture.
RUNTIMES = {
    USDC: 'c1bcd4dc4f30c4dcf6c9fe462abeaf2efefc065dcb4dec74996e471f1ce219b4',
    LOGIC: '21a831a7cff1a353b295490f43a66e48e55d1c76c60cd89b24138efd8e8b7c8a',
    WETH: '5566bf50796faf93c9b6f6adacd3b32c70bfe16b48ffc59db6cd144cbdc89739',
}
# keccak(CALLER || i), keccak(RECIPIENT || i), keccak(ROUTER || keccak(CALLER || i+1)).
# All inputs are 32-byte words. i is 9 for USDC and 3 for WETH9.
SLOTS = {
    USDC: ('0xc3aaf48bf6b623676361db28158fa918628dc5d0e85297423586b6e688eb2a36',
           '0x5c355215b230dbb90262ca17b2dbbc1e42eb2ade1ff7f3f505da19495bc46809',
           '0x146e5b10a479bef0cd62fd4f914c9a760c26edebb50ddb8a0c5b3a68d9cab133'),
    WETH: ('0x31b78bf15b3e4d82fe67920edae1c802a712d30fa07b97672891c4dfb022810a',
           '0x6b87bd571f026c7d03e487e92bea3dcff28c8593dac04b90100c582aa7d278b6',
           '0x6aa4e03df3d9500e1097cbb5696cac3fb992b1567cf1aae62f868ffbc7573fa6'),
}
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


def verify_call(step, sell, limit, reset, chain_id):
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
    require(approval['chainKey'] == f'evm:{chain_id}' and approval['action'] == ('RESET' if reset else 'APPROVE')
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
            approval['transaction'] == {'chainId': hex(chain_id), 'from': CALLER, 'to': sell, 'value': '0x0',
                                        'data': data}, 'approval calldata or limit')


def verify_row(row, resets=False, archived=False, *, chain_id=1):
    require(chain_id == 1 or (chain_id == 31337 and not archived), 'unsupported approval chain or token pair')
    fields(row, 'mode sellToken buyToken approval buildError anchor grant swap publicTransactionsSubmitted'
           + (' reset' if resets else ''))
    mode, sell, buy = row['mode'], row['sellToken'], row['buyToken']
    tokens = (USDC, WETH) if archived else TOKENS
    require(mode in KINDS and (sell, buy) in (tokens, tokens[::-1]) and row['publicTransactionsSubmitted'] is False,
            'unsupported scope')
    anchor, grant, swap = (row[key] for key in ('anchor', 'grant', 'swap'))
    fields(swap, MINED + ' quoteId quoteBlockHash quoteBlockNumber spent received unusedInput allowanceAfter')
    out = mode == 'EXACT_OUT'
    # Same 3000-tier pool, one million atoms and 50 bps slippage as the six-chain grid.
    spent, received = (1003012, 1000000) if out else (1000000, 996999)
    limit = (spent * 10050 + 9999) // 10000 if out else spent
    verify_call(row, sell, limit, False, chain_id)
    quotes, mined = [anchor, swap], [grant, swap]
    if resets:
        reset = row['reset']
        fields(reset, 'anchor approval buildError grant')
        verify_call(reset, sell, limit, True, chain_id)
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


def payer_balance(bundle, quote_block, transaction, chain_id):
    fixture, ctx = bundle['fixture'], bundle['transaction_context']
    anchor, env = fixture['state_anchor'], fixture['execution_environment']
    require(anchor['chain_key'] == f'evm:{chain_id}' and ctx['chain_id'] == env['chain_id'] == chain_id
            and (chain_id != 31337 or env['fork'] == 'cancun')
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


def captured(bundle, address):
    matches = [a for a in bundle['fixture']['accounts'] if a['address'] == address]
    require(len(matches) == 1 and matches[0]['exists'] is True, 'missing or duplicate captured contract')
    return matches[0]


def check_word(account, slot, expected, name):
    words = [entry['value'] for entry in account['storage'] if entry['slot'] == slot]
    require(words == [f'0x{expected:064x}'], 'captured ' + name)


def check_tokens(bundle, sell, expected, seed, chain_id):
    if sell in TOKENS and chain_id == 1:
        check_word(captured(bundle, sell), ALLOWANCE_SLOT, expected, 'allowance')
        return
    local = chain_id == 31337
    runtimes = dict.fromkeys(TOKENS, APPROVED_TOKEN_SHA) if local else RUNTIMES
    require(bundle['v3_executor']['token_code_sha256'] == {t: runtimes[t] for t in (TOKENS if local else SLOTS)},
            'captured executor token pins')
    for address, pin in runtimes.items():
        account = captured(bundle, address)
        code = account['code']
        require(isinstance(code, str) and re.fullmatch(r'0x[0-9a-f]+', code)
                and sha256(bytes.fromhex(code[2:])).hexdigest() == pin, 'captured runtime')
        if local:
            check_word(account, ALLOWANCE_SLOT, expected if address == sell else seed, 'allowance')
        if address == USDC:
            check_word(account, POINTER, int(LOGIC, 16), 'USDC implementation')
        if address in SLOTS:
            payer, recipient, allowance = SLOTS[address]
            # Approval must leave both token balances (including blacklist
            # bits) and the opposite token's allowance unchanged.
            check_word(account, payer, 1000000000, 'token balance')
            check_word(account, recipient, 0, 'recipient balance')
            check_word(account, allowance, expected if address == sell else seed, 'allowance')


def verify(rows, directory, resets=False, archived=False, *, chain_id=1):
    require(type(rows) is list and len(rows) == 4, 'expected four approval flows')
    tokens = (USDC, WETH) if archived else TOKENS
    require({verify_row(row, resets, archived, chain_id=chain_id) for row in rows}
            == {(mode, token) for mode in KINDS for token in tokens}, 'missing approval direction or mode')
    # Every branch rewinds to the same initial ledger.
    starts = [row['reset'] if resets else row for row in rows]
    origins = {(r['anchor']['blockHash'], r['anchor']['blockNumber'], r['grant']['nonce']) for r in starts}
    require(len(origins) == 1, 'mixed starting ledger or payer nonce')
    mined = [row[key] for row in rows for key in ('grant', 'swap')]
    if resets:
        # On the two branches for the same token, approve(router, 0) is
        # identical down to nonce and gas. Only that shared prefix may repeat.
        for token in tokens:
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
        start = payer_balance(initial, steps[0][0]['anchor'], steps[0][0]['grant'], chain_id)
        check_tokens(initial, sell, int(resets), int(resets), chain_id)
        before = start
        for step, path, following in steps:
            refreshed, _ = read(path / 'bundle.json')
            grant = step['grant']
            after = payer_balance(refreshed, grant, following, chain_id)
            check_tokens(refreshed, sell, number(step['approval']['amount']), int(resets), chain_id)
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
    parser.add_argument('--usdc', type=Path)
    parser.add_argument('--usdc-resets', type=Path)
    parser.add_argument('--local-31337', action='store_true', help='require chain 31337 and pinned ApprovedToken runtimes')
    args = parser.parse_args()
    if args.local_31337 and (args.usdc or args.usdc_resets):
        parser.error('archived USDC/WETH grants require Ethereum')
    chain_id = 31337 if args.local_31337 else 1
    network = 'local 31337' if args.local_31337 else 'Ethereum'
    for grants, reset, archived in [(args.grants, False, False), (args.resets, True, False),
                                    (args.usdc, False, True), (args.usdc_resets, True, True)]:
        if grants is None:
            continue
        for mode, token, approval, swap, total in verify(read(grants)[0], grants.parent, reset, archived, chain_id=chain_id):
            print(f'{mode} {token} reset={reset} approvalWei={approval} swapWei={swap} totalWei={total}')
        print(f'Verified 4 controlled {network} V3 approval and swap flows (reset={reset}, archived={archived}).')

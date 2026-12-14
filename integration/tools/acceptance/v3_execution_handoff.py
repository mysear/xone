#!/usr/bin/env python3
"""Rebuild the six-chain local SwapRouter handoff from the original HTTP transcripts."""
import argparse
from pathlib import Path
import json
import re

from enriched_grid_test import canonical
from grid_parity import read, require
from joint_quote_window import ACTIVE_SHARED_POLICIES, audit_search_policy


PORTABLE = 'CONTROLLED_V3_LOCAL_REPLAY_AND_GANACHE_MINING'
ARB = 'CONTROLLED_V3_LOCAL_SHANGHAI_SUBSET_WITH_MOCK_POSTER_FEES'
OP = 'CONTROLLED_ISTHMUS_V3_SIGNED_REPLAY_AND_SYNTHETIC_RPC_OBSERVATIONS'
VERSIONS = {
    1: 'uniswap-v3-swap-router-v4', 137: 'polygon-v3-local-shanghai-subset-v1',
    43114: 'avalanche-v3-local-shanghai-subset-v1', 42161: 'arbitrum-one-v3-local-shanghai-subset-v1',
}
TOKENS = ('0x5b1869d9a4c187f2eaa108f3062412ecf0526b24', '0xcfeb869f69431e42cdb54a4f4f105c19c080a601')
POOL = '0x17fdb821fd3a027fd1d6629af344a57c2873a998'
ROUTER = '0xc89ce4735882c9f0f0fe26686c53074e09b0d550'
CALLER = '0x90f8bf6a479f320ead074411a4b0e7944ea8c9c1'
RECIPIENT = '0xffcf8fdee72ac11b5c542428b35eef5769c409f0'
KINDS = ('EXACT_IN', 'EXACT_OUT')


def load(portable, arbitrum, op):
    rows = []
    for directory, scope, count in [(portable, PORTABLE, 12), (arbitrum, ARB, 4), (op, OP, 16)]:
        data, _ = read(directory / 'report.json')
        require(data['scope'] == scope and data['publicTransactionsSubmitted'] is False
                and len(data['rows']) == count, 'report scope or coverage')
        for row in data['rows']:
            if scope == ARB:
                prefix = row['build']['prefix']
                require(prefix in {d + '-' + k for d in ('ZERO_FOR_ONE', 'ONE_FOR_ZERO') for k in KINDS}
                        and prefix == row['direction'] + '-' + row['mode'], 'Arbitrum row')
                quote, _ = read(directory / (prefix + '-quote.json'))
                build, _ = read(directory / (prefix + '-build.json'))
                receipts, _ = read(directory / (prefix + '-receipts.json'))
                wallet = row['build']['wallet']
                # The recorded RPC calls come from the three-transaction replay.
                for name in ('success', 'reverted'):
                    single = wallet[name]
                    multi = wallet['multi' + name.capitalize()]
                    check_location(single['result'])
                    require(single['gasUsed'] == multi['gasUsed']
                            and all(single['result'][key] == multi['result'][key] for key in
                                    ('hash', 'status', 'spent', 'received', 'feeWei', 'unusedInput')),
                            'Arbitrum single and multi settlements disagree')
                require(row['selectedPlanHash'] == quote['planHash'] and row['build']['buildHash'] == build['buildHash'],
                        'Arbitrum quote selection')
                row = dict(quote=quote, build=build, receipts=receipts, verified=row['build']['signature']['result'],
                           success=wallet['multiSuccess']['result'], reverted=wallet['multiReverted']['result'],
                           gases=[wallet[k]['gasUsed'] for k in ('multiSuccess', 'multiReverted')], direction=row['direction'])
            rows.append((scope, row))
    return rows


def check_quote(q, chain, sold, bought, out):
    b, snap, mode = q['executionBinding'], q['snapshotRef'], q['kind']
    expires = q['validity']['expiresAtMs']
    audit_search_policy(q)
    require(q['searchPolicyLimits']['policyVersion'] in ACTIVE_SHARED_POLICIES
            and q['engineVersion'] == ('xone-router-exact-out/0.1' if out else 'xone-router/0.1')
            and q['verification']['level'] == 'INDICATIVE' and q['quoteViewId'] == canonical(snap)
            and snap['block']['chain_key'] == chain and snap['block']['timestamp_ms'] < expires,
            'quote version or snapshot')
    token_in, token_out = b['sellToken'], b['buyToken']
    require((token_in, token_out) in (TOKENS, TOKENS[::-1]) and b['caller'] == CALLER
            and b['recipient'] == RECIPIENT and b['allowedProtocols'] == ['uniswap-v3']
            and b['touchedPoolIds'] == [POOL], 'unexpected route or wallet')
    request = dict(chainKey=chain, mode=mode, caller=CALLER, recipient=RECIPIENT,
                   sellToken=token_in, buyToken=token_out, verification='FAST', slippageBps=50)
    request.update(dict(buyAmount=bought, maxSellAmount='1100000') if out else dict(sellAmount=sold))
    normalized = dict(request, constraints=None)
    normalized['kind'] = normalized.pop('mode')
    identity = dict(request=normalized, view_id=q['quoteViewId'],
                    policy=q['economicPolicyHash'], engine=q['engineVersion'],
                    candidate_search=q['quality']['candidateSearch']['strategy'],
                    search_policy_hash=q['searchPolicyHash'])
    if chain == 'evm:42161':
        ranking = q['quality']['costRanking']
        identity['candidate_price_book'] = [ranking['priceBookHash'], ranking['publicationRevision']]
    require(q['requestHash'] == canonical(identity), 'request hash')
    context = dict(chain_key=chain, sell_token=token_in, buy_token=token_out, caller=CALLER,
                   recipient=RECIPIENT, deadline_ms=expires, slippage_bps=50)
    plan = dict(context=context, snapshot=snap, economic_policy_hash=q['economicPolicyHash'])
    if out:
        maximum = str((int(sold)*10050+9999)//10000)
        require(q['inputBudget'] == '1100000' and q['buyAmount'] == bought == q['minBuyAmount']
                and q['requiredSellAmount'] == sold and q['maxSellAmount'] == maximum
                and q['unusedInputBudget'] == str(1100000-int(sold)), 'ExactOut budget')
        plan.update(engine=q['engineVersion'], max_sell_amount=maximum,
                    allocation=dict(routes=q['routes'], input_budget=q['inputBudget'], required_input=sold,
                                    unused_input_budget=q['unusedInputBudget'], target_output=bought))
    else:
        maximum = sold
        require(q['sellAmount'] == sold and q['minBuyAmount'] == str(int(bought)*9950//10000), 'ExactIn limits')
        plan.update(allocation=dict(routes=q['routes'], sell_amount=sold, gross_buy_amount=bought,
                                    net_buy_amount=bought, refund='0'))
    plan['min_buy_amount'] = q['minBuyAmount']
    require(q['planHash'] == canonical(plan) and q['refund'] == '0', 'plan hash')
    require(b['version'] == 'xone-execution-binding/1' and b['mode'] == mode and b['expiresAtMs'] == expires
            and b['maxSellAmount'] == (maximum if out else None) and b['executionSelectionHash'] is None
            and all(q[key] == b[key] for key in ('chainKey', 'planHash', 'requestHash', 'quoteViewId',
                                                  'consumedIn', 'grossBuyAmount', 'minBuyAmount', 'refund'))
            and b['routesHash'] == canonical(q['routes']) and b['costsHash'] == canonical(q['costs'])
            and q['executionBindingHash'] == canonical(b), 'execution binding')
    identity = dict(request_hash=q['requestHash'], plan_hash=q['planHash'], expires=expires,
                    execution_binding_hash=q['executionBindingHash'])
    if out or 'routeSettlements' in q:
        tag = 'exact-out-route-settlement/v1' if out else 'exact-in-route-settlement/v1'
        identity['route_settlement_hash'] = canonical([tag, q['planHash'], q['routeSettlements']])
        require(identity['route_settlement_hash'] == q['routeSettlementHash'], 'settlement hash')
    require(q['quoteId'] == ('xo-' if out else '') + canonical(identity), 'quote ID')
    return maximum, request


def check_build(q, build, maximum, out):
    b = q['executionBinding']
    require(build['executionAdapterVersion'] == 'uniswap-v3-swap-router/2'
            and build['executionScope'] == 'SELECTED_QUOTE' and build['authority'] == 'PROVIDED_LOCAL_STATE'
            and build['requiresSignature'] is True and build['quoteKind'] == q['kind']
            and build['costsHash'] == b['costsHash'] and build['expiresAtMs'] == b['expiresAtMs']
            and all(build[k] is False for k in ('productionReady', 'submitted', 'signed', 'verified', 'ready'))
            and all(build[k] == q[k] for k in ('quoteId', 'planHash', 'snapshotRef', 'quoteViewId', 'executionBindingHash'))
            and build['buildHash'] == canonical({k: v for k, v in build.items() if k != 'buildHash'}), 'template')
    leg, = build['legs']
    hop, = leg['hops']
    require(hop['pool_id'] == POOL and hop['zero_for_one'] is (b['sellToken'] == TOKENS[0])
            and leg['quoted_input'] == q['consumedIn'] and leg['quoted_output'] == q['grossBuyAmount']
            and leg['input_limit'] == build['approvalForMaximumInput']['requiredInput'] == maximum
            and leg['min_output'] == q['minBuyAmount'] and build['executor']['target'] == ROUTER
            and build['executor']['code_sha256'] == 'ac42571f69b9cdb181364292d6e48794023978e58d20c5bab06a0d6ab4f999af',
            'route or deployment')
    limits = [int(maximum), int(q['minBuyAmount'])]
    tokens = [b['sellToken'][2:], b['buyToken'][2:]]
    selector = '0xc04b8d59'
    if out:
        limits.reverse()
        tokens.reverse()
        selector = '0xf28c0498'
    words = [32, 160, int(RECIPIENT, 16), b['expiresAtMs']//1000, *limits, 43]
    data = selector + ''.join(f'{n:064x}' for n in words) + '000bb8'.join(tokens).ljust(128, '0')
    tx = {'from': CALLER, 'to': ROUTER, 'value': '0', 'chain_key': q['chainKey'], 'data': data}
    bound = dict(transaction=tx, executor=build['executor'], legs=build['legs'],
                 code_dependencies=build['codeDependencies'], input_limit=maximum, min_output=q['minBuyAmount'],
                 quoted_input=q['consumedIn'], quoted_output=q['grossBuyAmount'], exact_out=out, binding_hash='')
    require(tx == build['transaction'] and build['transactionCommitment'] == canonical([tx, build['transactionContext']])
            and build['bindingHash'] == canonical([build['executionAdapterVersion'], q['planHash'], q['snapshotRef'], bound]),
            'calldata or binding')


def check_location(item):
    require(re.fullmatch('0x[0-9a-f]{64}', item['blockHash']) and int(item['blockHash'], 16)
            and re.fullmatch('[1-9][0-9]*', item['blockNumber'])
            and re.fullmatch('0|[1-9][0-9]*', item['transactionIndex'])
            and type(item['transactionCount']) is int
            and 0 <= int(item['transactionIndex']) < item['transactionCount'], 'receipt location')


def check_arb_receipt(trace, summary, gas, price, success):
    tx_hash = summary['hash']
    number = hex(int(summary['blockNumber']))
    index = int(summary['transactionIndex'])

    def observed(method, params):
        results = [x['result'] for x in trace['records'] if x['method'] == method and x['params'] == params]
        require(len(results) == 1, 'missing or ambiguous Arbitrum receipt evidence')
        return results[0]

    r = observed('eth_getTransactionReceipt', [tx_hash])
    block = observed('eth_getBlockByNumber', [number, False])
    require(trace['hash'] == r['transactionHash'] == tx_hash and r['blockNumber'] == block['number'] == number
            and r['blockHash'] == summary['blockHash'] == block['hash']
            and r['transactionIndex'] == hex(index) and len(block['transactions']) == summary['transactionCount']
            and block['transactions'][index] == tx_hash and r['status'] == ('0x1' if success else '0x0')
            and r['from'] == CALLER and r['to'] == ROUTER and r['gasUsed'] == gas
            and r['effectiveGasPrice'] == hex(price), 'Arbitrum RPC receipt')


def check_fees(scope, row, chain_id, tx_type):
    build = row['build']
    ctx = build['transactionContext']
    price = int(ctx['gas_price'])
    if scope == OP:
        f, reserve = row['opFees'], row['reserve']
        e = build['executionEnvironment']
        require(build['purpose'] == 'LOCAL_HISTORICAL_OP_SIGNED_SIMULATION'
                and e['fork'] == 'op-isthmus' and build['preSignatureFeeReserve'] == reserve
                and f == row['verified']['opFees'] and reserve['sourceBalanceCoversUpperBound'] is True
                and reserve['rollupAttributesSha256'] == f['rollupAttributesSha256']
                and build['chainFeeCompleteness'] == 'AWAITING_SIGNED_ENVELOPE'
                and f['chainFeeCompleteness'] == 'SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION', 'OP evidence')
        effective = min(price, int(e['base_fee'])+int(ctx['max_priority_fee_per_gas'])) if tx_type == '0x2' else price
        gas = f['evmGasUsed']
        total = gas*effective + int(f['l1DataFeeWei']) + int(f['operatorFeeWei'])
        require(f['gasPriceWei'] == str(effective) and f['evmFeeWei'] == str(gas*effective)
                and f['operatorFeeWei'] == str(71+gas*20000//1000000)
                and 0 < int(f['l1DataFeeWei']) <= int(reserve['maximumL1DataFeeNative'])
                and f['totalChargedWei'] == f['payerNetDebitWei'] == str(total)
                and total <= int(f['maximumFundingNative']) <= int(reserve['maximumTotalFeeNative']), 'OP charges')
        for k in ('success', 'reverted'):
            r = row[k]
            require(r['executionFeeWei'] == f['evmFeeWei'] and r['operatorFeeWei'] == f['operatorFeeWei']
                    and r['l1FeeWei'] == f['l1DataFeeWei'] and r['feeWei'] == r['payerNetDebitWei'] == str(total),
                    'OP synthetic receipt')
        return
    require(build['simulatorVersion'] == 'provided-local-state/' + VERSIONS[chain_id], 'simulation version')
    if scope == PORTABLE:
        branches = {item['failed']: item for item in row['branches']}
        require(len(branches) == len(row['branches']) == 2, 'mined branches')
        for failed, name in [(False, 'success'), (True, 'reverted')]:
            branch, result = branches[failed], row[name]
            before, after = (list(map(int, branch[k])) for k in ('before', 'after'))
            fee = int(branch['gasUsed'], 16)*price
            if chain_id == 1:
                # ApprovedToken starts at 1e9. The failed branch clears only
                # this allowance before the signed transaction is mined.
                initial = 0 if failed else 1_000_000_000
                require(result.get('allowanceBefore') == branch['before'][2] == str(initial)
                        and result.get('allowanceAfter') == branch['after'][2] == str(initial-int(result['spent'])),
                        'Ethereum proven router allowance')
            if chain_id == 1 and failed:
                # The raw Ganache receipt commits a noncanonical zero status.
                # Never substitute its canonical replay for the VM identity.
                original = branch['blockHash']
                require(branch.get('canonicalReceiptReplay') is True and result.get('canonicalReceiptReplay') is True
                        and isinstance(original, str) and re.fullmatch('0x[0-9a-f]{64}', original) and int(original, 16)
                        and original == result.get('ganacheBlockHash') and original != result['blockHash']
                        and branch.get('replayBlockHash') == result['blockHash']
                        and 'ganacheBlockHash' not in branch and 'replayBlockHash' not in result,
                        'Ethereum revert VM or replay identity')
            else:
                require(branch['blockHash'] == result['blockHash']
                        and not {'canonicalReceiptReplay', 'ganacheBlockHash', 'replayBlockHash'}.intersection(branch),
                        'unexpected VM replay')
            require(branch['feeWei'] == result['feeWei'] == str(fee)
                    and before[3]-after[3] == fee and before[0]-after[0] == before[2]-after[2] == int(result['spent'])
                    and after[1]-before[1] == int(result['received']), 'mined balance changes')
    else:
        for gas, name in zip(row['gases'], ('success', 'reverted'), strict=True):
            check_arb_receipt(row['receipts'][name], row[name], gas, price, name == 'success')
            require(row[name]['feeWei'] == str(int(gas, 16)*price), 'Arbitrum mined fees')
    require(row['success']['feeWei'] == build['fees']['evmFeeWei'] == str(build['fees']['evmGasUsed']*price),
            'execution fee')


def check_row(scope, row):
    q, build, verified = row['quote'], row['build'], row['verified']
    chain, mode = q['chainKey'], q['kind']
    chain_id = build['transactionContext']['chain_id']
    require(chain == f'evm:{chain_id}' and mode in KINDS and chain_id in {
        PORTABLE: (1, 137, 43114), OP: (10, 8453), ARB: (42161,)}[scope], 'chain or mode')
    out = mode == 'EXACT_OUT'
    sold, bought = ('1003012', '1000000') if out else ('1000000', '996999')
    require((q['consumedIn'], q['grossBuyAmount']) == (sold, bought), 'fixed amount')
    maximum, request = check_quote(q, chain, sold, bought, out)
    if scope == PORTABLE:
        require(row['request'] == request, 'wire request')
    check_build(q, build, maximum, out)
    tx_hash = verified['transactionHash']
    expected = dict(quoteId=q['quoteId'], buildHash=build['buildHash'], transactionHash=tx_hash,
                    signatureVerified=True, caller=CALLER, submitted=False, ready=False, productionReady=False)
    if scope == OP:
        expected['opFees'] = row['opFees']
    require(re.fullmatch('0x[0-9a-f]{64}', tx_hash) and int(tx_hash, 16) and verified == expected,
            'signature response')
    tx_type = '0x2' if 'max_priority_fee_per_gas' in build['transactionContext'] else '0x0'
    b = q['executionBinding']
    direction = 'ZERO_FOR_ONE' if b['sellToken'] == TOKENS[0] else 'ONE_FOR_ZERO'
    for name, status in [('success', 'SUCCESS'), ('reverted', 'REVERTED')]:
        item = row[name]
        check_location(item)
        if scope != PORTABLE or chain_id != 1:
            require(not {'allowanceBefore', 'allowanceAfter'}.intersection(item), 'unexpected allowance evidence')
            require('ancestry' not in item, 'unexpected execution ancestry')
        else:
            ancestry = item.get('ancestry')
            require(ancestry == dict(source='RPC', links=0) and type(ancestry['links']) is int,
                    'Ethereum inclusion-height ancestry')
        if not (scope == PORTABLE and chain_id == 1 and name == 'reverted'):
            require(not {'canonicalReceiptReplay', 'ganacheBlockHash', 'replayBlockHash'}.intersection(item),
                    'unexpected receipt replay')
        if scope != ARB:
            number = q['snapshotRef']['block']['number_or_slot'] + 1
            if scope == PORTABLE and name == 'reverted':
                number += 1  # the failed branch first clears the allowance in its own block
            require(item['transactionCount'] == 1 and item['blockNumber'] == str(number)
                    and item['coverage'] == 'COVERED'
                    and item['checkpoint'] == dict(hash=item['blockHash'], number=str(number)), 'witness checkpoint')
            if scope == OP:
                env = build['executionEnvironment']
                require(number == env['block_number'] and item['blockHash'] == env['block_hash'], 'OP location')
        paid, received = (sold, bought) if name == 'success' else ('0', '0')
        require(item['status'] == status and item['hash'] == tx_hash and item['spent'] == paid
                and item['received'] == received and int(item['feeWei']) > 0
                and item['unusedInput'] == str(int(maximum)-int(paid)), 'settlement or rollback')
    check_fees(scope, row, chain_id, tx_type)
    if scope == ARB:
        require(direction == row['direction'], 'Arbitrum direction')
    else:
        require(row['chain'] == chain and row['mode'] == mode and row['quoteId'] == q['quoteId']
                and row['planHash'] == q['planHash'] and row['bindingHash'] == build['bindingHash']
                and row['buildHash'] == build['buildHash'] and row['transactionHash'] == tx_hash
                and row.get('transactionType', '0x0') == tx_type and row['sellToken'] == b['sellToken']
                and row['buyToken'] == b['buyToken'] and row['paid'] == sold and row['received'] == bought
                and row['feeWei'] == row['success']['feeWei'] and row['unusedInput'] == row['success']['unusedInput'],
                'summary mismatch')
    sample = dict(chain=chain, mode=mode, direction=direction, transactionType=tx_type, source=scope,
                quoteId=q['quoteId'], planHash=q['planHash'], executionBindingHash=q['executionBindingHash'],
                bindingHash=build['bindingHash'], buildHash=build['buildHash'], transactionHash=tx_hash,
                paid=sold, received=bought, unusedInput=row['success']['unusedInput'],
                feeWei=row['success']['feeWei'], revertFeeWei=row['reverted']['feeWei'])
    if scope == PORTABLE and chain_id == 1:
        sample.update(canonicalReceiptReplay=True, ganacheBlockHash=row['reverted']['ganacheBlockHash'],
                      replayBlockHash=row['reverted']['blockHash'],
                      allowanceBefore=row['success']['allowanceBefore'], allowanceAfter=row['success']['allowanceAfter'],
                      revertAllowanceBefore=row['reverted']['allowanceBefore'],
                      revertAllowanceAfter=row['reverted']['allowanceAfter'])
    return sample


def verify(rows):
    require(len({r['quote']['searchPolicyLimits']['policyVersion'] for _, r in rows}) == 1, 'mixed V3 search policies')
    samples = [check_row(scope, row) for scope, row in rows]
    cells = {(r['chain'], r['mode'], r['direction']) for r in samples}
    variants = {(r['chain'], r['mode'], r['direction'], r['transactionType']) for r in samples}
    require(len(cells) == 24 and len(variants) == len(samples) == 32, 'coverage or duplicate variant')
    for key in ('transactionHash', 'buildHash'):
        require(len({r[key] for r in samples}) == len(samples), 'duplicate ' + key)
    return dict(scope='CONTROLLED_V3_HTTP_TO_SIGNED_SETTLEMENT', publicTransactionsSubmitted=False,
                samePlanAsFixedMainnetGrid=False, syntheticOpReceipts=True, cells=len(cells), samples=samples)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('portable', 'arbitrum', 'op', 'output'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    report = verify(load(args.portable, args.arbitrum, args.op))
    with args.output.open('x') as out:
        json.dump(report, out, indent=2)
        out.write('\n')
    print('Verified 24 V3 cells across 32 controlled executions.')

"""Addressed plans on isolated captured RPC slots, never a common historical Bank."""
import base64
import re
import struct

from bank_grid_parity import amounts, bind_plan, canonical
from grid_commitment import verify_search_policy
from r01_public_catalog_solana_process import CHAIN, FRESHNESS, SPECS, read_http, recorded_http_body
from r01_public_catalog_solana_bank import decode_token_account, run_native_accounts
from r01_public_catalog_solana_rebuild import VerificationError, digest, require, token_delta


def _check_wire(fixture, swap, context, exact_out, forward, amount, limit):
    # run_native_accounts loaded the pinned solders runtime. Read the actual
    # instruction in the local transaction, not the encoder's summary fields.
    from solders.transaction import Transaction

    wire = base64.b64decode(swap['transaction_base64'], validate=True)
    message = Transaction.from_bytes(wire).message
    instruction, = message.instructions
    keys = [str(key) for key in message.account_keys]
    data = bytes(instruction.data)
    require(keys[0] == context['caller'] and message.header.num_required_signatures == 1
            and keys[instruction.program_id_index] == fixture.manifest['catalog_row']['address']
            and [keys[i] for i in instruction.accounts] == [m['address'] for m in swap['accounts']]
            and data == base64.b64decode(swap['instruction_data_base64'], validate=True),
            'bound-grid-native-wire')
    if fixture.label == 'cpmm':
        name = 'swap_base_output' if exact_out else 'swap_base_input'
        if exact_out:
            amount, limit = limit, amount
        flags = b''
        size = 24
    else:
        name = 'swap_v2' if fixture.label == 'clmm' else 'swap'
        flags = bytes([not exact_out]) + (bytes([forward]) if name == 'swap' else b'')
        size = 40 + len(flags)
    require(len(data) == size and data[:8].hex() == digest(('global:' + name).encode())[:16]
            and struct.unpack_from('<QQ', data, 8) == (amount, limit) and data[40:] == flags,
            'bound-grid-native-limits')
    return digest(wire)


def replay_bound_settlement(fixture, bound):
    """Re-execute a checked single-pool plan with its own limits, on synthetic SPL accounts."""
    plan = bound['evidence']['body']['execution_plan']
    context, allocation = plan['context'], plan['allocation']
    quote = bound['response']['body']
    pool = fixture.manifest['pool']
    forward = context['sell_token'] == pool['mint_a']
    exact_out = quote['kind'] == 'EXACT_OUT'
    amount = int(allocation['target_output' if exact_out else 'sell_amount'])
    limit = int(plan['max_sell_amount' if exact_out else 'min_buy_amount'])
    native = run_native_accounts(
        fixture.manifest, fixture.accounts, fixture.binding, fixture.clock, a_to_b=forward,
        amount=limit if exact_out else amount, minimum_amount_out=int(plan['min_buy_amount']),
        exact_out=amount if exact_out else None)
    swap = native['cases'][1]
    require(native['controlled_net_recipient_verified'] is True and swap['success'] is True
            and native['payer'] == context['caller'] != context['recipient'] == native['recipient'],
            'bound-grid-native-identity')
    wire_sha = _check_wire(fixture, swap, context, exact_out, forward, amount, limit)
    source, destination = [entry['address'] for entry in native['local_overrides']]
    vault_in, vault_out = (pool['vault_a'], pool['vault_b']) if forward else (pool['vault_b'], pool['vault_a'])
    sold, bought = int(quote['consumedIn']), int(quote['grossBuyAmount'])
    accounts = {}
    for role, address, mint, owner, expected in (
        ('payer', source, context['sell_token'], context['caller'], -sold),
        ('recipient', destination, context['buy_token'], context['recipient'], bought),
        ('input_vault', vault_in, context['sell_token'], None, sold),
        ('output_vault', vault_out, context['buy_token'], None, -bought),
    ):
        before, after = (decode_token_account(swap[side][address]) for side in ('before', 'after'))
        delta = token_delta(before, after, mint, owner or before['owner'])
        require(delta == expected, 'bound-grid-native-balance:' + role)
        accounts[role] = dict(address=address, mint=mint, owner=before['owner'], before=str(before['amount']),
                              after=str(after['amount']), delta=str(delta))
    return dict(synthetic_local_funding=True, unit='token-atom', plan_hash=plan['plan_hash'],
                transaction_sha256=wire_sha, min_buy_amount=plan['min_buy_amount'],
                max_sell_amount=plan.get('max_sell_amount'), accounts=accounts)


def _verify_binding(q, req, protocol, pool_id):
    """Reconstruct the single-route commitments without trusting the cached IDs."""
    out = req['kind'] == 'EXACT_OUT'
    engine = 'xone-router-exact-out/0.1' if out else 'xone-router/0.1'
    request_hash = canonical(dict(
        request=req, view_id=q['quoteViewId'], policy=q['economicPolicyHash'], engine=engine,
        candidate_search=q['quality']['candidateSearch']['strategy'], search_policy_hash=q['searchPolicyHash']))
    require(q['engineVersion'] == engine and q['requestHash'] == request_hash,
            'bound-grid-request-hash')
    (key, view_id), = q['protocolViewIds'].items()
    name, adapter = key.split('@')
    require(name == protocol and adapter and view_id, 'bound-grid-protocol-view')
    deadline = q['validity']['expiresAtMs']
    require(type(deadline) is int and deadline > 0, 'bound-grid-deadline')
    binding = dict(
        version='xone-execution-binding/1', chainKey=CHAIN, mode=req['kind'],
        planHash=q['planHash'], executionSelectionHash=None, requestHash=request_hash,
        quoteViewId=q['quoteViewId'], expiresAtMs=deadline, caller=req['caller'],
        recipient=req['recipient'], sellToken=req['sellToken'], buyToken=req['buyToken'],
        consumedIn=q['consumedIn'], grossBuyAmount=q['grossBuyAmount'], minBuyAmount=q['minBuyAmount'],
        maxSellAmount=q['maxSellAmount'] if out else None, refund='0',
        allowedProtocols=[protocol], touchedPoolIds=[pool_id],
        steps=[dict(routeIndex=0, hopIndex=0, poolId=pool_id, protocol=protocol,
                    adapterVersion=adapter, protocolViewId=view_id)],
        routesHash=canonical(q['routes']), costsHash=canonical(q['costs']))
    require(canonical(binding) == canonical(q['executionBinding']) == q['executionBindingHash']
            and 'executionSelectionHash' not in q, 'bound-grid-execution-binding')
    identity = dict(plan_hash=q['planHash'], expires=deadline, request_hash=request_hash,
                    execution_binding_hash=q['executionBindingHash'])
    if out:
        settlement = canonical(['exact-out-route-settlement/v1', q['planHash'], q['routeSettlements']])
        require(settlement == q['routeSettlementHash'], 'bound-grid-settlement')
        identity['route_settlement_hash'] = settlement
    else:
        require('routeSettlementHash' not in q and 'maxSellAmount' not in q, 'bound-grid-input-limits')
    require(q['quoteId'] == ('xo-' if out else '') + canonical(identity), 'bound-grid-quote-id')


def _verify_cached_quote(q, evidence, profile, prior_quotes=None):
    require(evidence['expired'] is False and evidence['snapshot_valid'] is True
            and evidence['price_current'] is True,
            'bound-grid-cached-quote')
    original = evidence['quote']
    if profile == 'solana_joint':
        # Repeated requests refresh the returned age while preserving the
        # first published evidence for the same ID. All other fields are pinned.
        first, current = original['stateAgeMs'], q['stateAgeMs']
        timestamp = original['snapshotRef']['block']['timestamp_ms']
        expires = original['validity']['expiresAtMs']
        require(all(type(value) is int for value in (first, current, timestamp, expires))
                and 0 <= first <= current <= FRESHNESS and 0 < timestamp <= timestamp + current < expires,
                'bound-grid-cached-age')
        if prior_quotes is not None and q['quoteId'] in prior_quotes:
            pin, last_age = prior_quotes[q['quoteId']]
            require(canonical(original) == pin and last_age <= current, 'bound-grid-cache-pin')
            original = dict(original, stateAgeMs=current)
    require(canonical(original) == canonical(q), 'bound-grid-cached-quote')


def _verify_plan(fixture, native, req, estimate, q, evidence, *, profile='solana', prior_quotes=None):
    _verify_cached_quote(q, evidence, profile, prior_quotes)
    require(q.get('estimateOnly', False) is False and estimate['estimateOnly'] is True
            and q['verification']['level'] == 'INDICATIVE' and q['verification']['success'] is False
            and q['chainKey'] == req['chainKey'] == CHAIN and q['kind'] == req['kind'],
            'bound-grid-quote-mode')
    # Reconstruct each policy, including the effective limits disclosed for
    # this request. Matching two unverified hashes cannot establish those limits.
    for response in (q, estimate):
        verify_search_policy(req, response, profile=profile)
    # Bound quotes need not repeat the execution binding's mint pair at the
    # top level. When present, those fields must agree with the fixed request.
    for key in ('sellToken', 'buyToken'):
        require(estimate[key] == req[key] == q['executionBinding'][key]
                and (key not in q or q[key] == req[key]), 'bound-grid-token:' + key)
    for key in ('chainKey', 'kind', 'snapshotRef', 'quoteViewId', 'graphVersion',
                'protocolViewIds', 'economicPolicyHash', 'searchPolicyHash', 'searchPolicyLimits', 'routes'):
        require(canonical(q[key]) == canonical(estimate[key]), 'bound-grid-estimate-mismatch:' + key)
    block = q['snapshotRef']['block']
    require(block['chain_key'] == CHAIN and block['number_or_slot'] == fixture.slot
            and block['hash'] == fixture.block['blockhash'], 'bound-grid-slot')
    pool = fixture.manifest['pool']
    protocol = SPECS[fixture.label][1]
    route, = q['routes']
    path = route if req['kind'] == 'EXACT_OUT' else route['path']
    edge, = path['edges']
    pair = [pool['mint_a'], pool['mint_b']]
    forward = req['sellToken'] == pair[0]
    require(path['tokens'] == [req['sellToken'], req['buyToken']] == (pair if forward else pair[::-1])
            and edge['pool_id'] == pool['pool'] and edge['protocol'] == protocol
            and edge['zero_for_one'] is forward and edge['to'] == req['buyToken']
            and edge.get('from_token', req['sellToken']) == req['sellToken'], 'bound-grid-route')
    bind_plan(req, q, evidence['execution_plan'])
    sold, bought = amounts(req, q, route, path, planned=True)
    result = native['cases'][1]
    require(native['controlled_net_recipient_verified'] is True
            and bought == str(result['net_recipient_raw_delta']) == estimate['grossBuyAmount']
            and sold == q['consumedIn'], 'bound-grid-native-delta')
    if req['kind'] == 'EXACT_OUT':
        require(sold == str(result['required_input_raw']) == estimate['requiredSellAmount'],
                'bound-grid-native-required-input')
    else:
        floor = int(bought) * (10000 - req['slippageBps']) // 10000
        require(q['minBuyAmount'] == str(floor) and sold == estimate['consumedIn'],
                'bound-grid-minimum-output')
    _verify_binding(q, req, protocol, pool['pool'])


def check_bound_cell(fixture, native, request, estimate, *, router_url=None, token=None, recorded=None,
                     profile='solana', quote_http=None, prior_quotes=None):
    """Bind one prevalidated address-free cell to its native payer and distinct recipient."""
    require(profile in ('solana', 'solana_joint'), 'bound-grid-profile')
    req = dict(request, caller=native['payer'], recipient=native['recipient'])
    require(req['caller'] and req['recipient'] and req['caller'] != req['recipient'], 'bound-grid-addresses')
    if recorded is None:
        require(router_url and token, 'bound-grid-missing-record')
        endpoint = '/v1/quote-exact-out' if req['kind'] == 'EXACT_OUT' else '/v1/quote'
        response = (quote_http or read_http)(router_url + endpoint, token, req, timeout=15)
        require(response['http_status'] == 200, f'bound-grid-quote-failed:{fixture.label}:{response.get("body")}')
        quote_id = response['body']['quoteId']
        require(re.fullmatch(r'(?:xo-)?[0-9a-f]{64}', quote_id), 'bound-grid-invalid-quote-id')
        evidence = read_http(f'{router_url}/internal/quotes/{quote_id}/evidence', token, timeout=15)
        recorded = dict(request=req, response=response, evidence=evidence)
    try:
        require(canonical(recorded['request']) == canonical(req), 'bound-grid-request')
        quote = recorded_http_body(recorded['response'])
        proof = recorded_http_body(recorded['evidence'])
        if profile == 'solana_joint':
            timing = recorded['response']['timing']
            start, end = timing['requested_ms'], timing['received_ms']
            timestamp, age = quote['snapshotRef']['block']['timestamp_ms'], quote['stateAgeMs']
            require(all(type(v) is int for v in (start, end, timestamp, age))
                    and start <= timestamp + age <= end, 'bound-grid-response-age')
        _verify_plan(fixture, native, req, estimate, quote, proof, profile=profile, prior_quotes=prior_quotes)
    except VerificationError:
        raise
    except (KeyError, TypeError, IndexError, AttributeError, ValueError) as error:
        raise VerificationError(f'bound-grid-invalid-evidence:{error}') from error
    return recorded

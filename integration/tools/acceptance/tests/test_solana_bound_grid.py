"""Check freshly captured addressed quotes against the original programs and changed evidence."""
import base64
import copy
import json
import os
from pathlib import Path
import sys
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import r01_public_catalog_solana_process as process
from r01_public_catalog_solana_bank import run_native_accounts
from r01_public_catalog_solana_rebuild import VerificationError, digest
from solana_bound_grid import canonical, check_bound_cell, replay_bound_settlement


def repack_http(record):
    raw = json.dumps(record['body'], sort_keys=True, separators=(',', ':')).encode()
    record.update(raw_body_base64=base64.b64encode(raw).decode(), body_sha256=digest(raw))


def changes(proof, out):
    quote = proof['quote']
    plan = proof['execution_plan']
    limit = 'maxSellAmount' if out else 'minBuyAmount'
    yield proof, 'expired', True
    yield proof, 'snapshot_valid', False
    yield proof, 'price_current', False
    yield quote, 'quoteId', 'f' * 64
    yield quote, 'requestHash', '0' * 64
    yield quote, 'sellToken', quote['executionBinding']['buyToken']
    yield quote, 'buyToken', quote['executionBinding']['sellToken']
    yield quote, limit, str(int(quote[limit]) + 1)
    yield quote['snapshotRef']['block'], 'number_or_slot', 0
    yield quote['costs'], 'changed', True
    yield quote['executionBinding'], 'recipient', quote['executionBinding']['caller']
    yield quote['executionBinding']['steps'][0], 'hopIndex', 1
    yield plan['context'], 'caller', plan['context']['recipient']
    yield plan['allocation']['routes'][0], 'amount_in', '0'
    if out:
        yield quote['routeSettlements'][0]['hops'][0], 'amountDelivered', '0'
        yield quote, 'unusedInputBudget', '0'


@unittest.skipUnless(os.environ.get('XONE_SOLANA_BOUND_RESULTS'), 'requires run --quote-only --bound-grid')
class BoundGridTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        with process.archived_live_bank_inputs() as inputs:
            cls.fixtures = {label: process.FixedBankRPC(label, clmm_window='nearest-three', **inputs)
                            for label in process.DEFAULT_LABELS}

    def check_protocol(self, label):
        fixture = self.fixtures[label]
        output = Path(os.environ['XONE_SOLANA_BOUND_RESULTS'])
        record = json.loads((output / label / 'result.json').read_text())
        for out, key in ((False, 'address_free_quotes'), (True, 'address_free_exact_out_quotes')):
            self.assertEqual(len(record[key]), 2)
            for index, forward in enumerate((True, False)):
                row = record[key][index]
                req = process.quote_grid_request(fixture.manifest['pool'], forward, out)
                native = run_native_accounts(
                    fixture.manifest, fixture.accounts, fixture.binding, fixture.clock, amount=1000000,
                    minimum_amount_out=1, a_to_b=forward, exact_out=15000 if out else None)
                args = fixture, native, req, process.recorded_http_body(row['response'])
                self.assertIs(check_bound_cell(*args, recorded=row['bound']), row['bound'])
                bound = row['bound']
                with patch('solana_bound_grid.run_native_accounts', return_value=native):
                    # The estimate used min=1 or the original input budget,
                    # not the cached plan's tighter slippage threshold.
                    with self.assertRaisesRegex(VerificationError, 'native-limits'):
                        replay_bound_settlement(fixture, bound)
                replay = run_native_accounts
                executions = []

                def capture(*args, **kwargs):
                    executions.append(replay(*args, **kwargs))
                    return executions[-1]

                with patch('solana_bound_grid.run_native_accounts', side_effect=capture):
                    settlement = replay_bound_settlement(fixture, bound)
                quote = bound['response']['body']
                self.assertEqual(settlement['plan_hash'], quote['planHash'])
                self.assertEqual(settlement['max_sell_amount'], quote.get('maxSellAmount'))
                self.assertEqual(settlement['min_buy_amount'], quote['minBuyAmount'])
                for role, delta in [('payer', -int(quote['consumedIn'])), ('recipient', int(quote['grossBuyAmount'])),
                                    ('input_vault', int(quote['consumedIn'])), ('output_vault', -int(quote['grossBuyAmount']))]:
                    account = settlement['accounts'][role]
                    self.assertEqual(int(account['after']) - int(account['before']), delta)
                    changed = copy.deepcopy(executions[0])
                    data = changed['cases'][1]['after'][account['address']]['data']
                    raw = bytearray(base64.b64decode(data[0]))
                    raw[64] ^= 1
                    data[0] = base64.b64encode(raw).decode()
                    with patch('solana_bound_grid.run_native_accounts', return_value=changed):
                        with self.assertRaisesRegex(VerificationError, 'native-balance:' + role):
                            replay_bound_settlement(fixture, bound)
                opposite_key = 'address_free_quotes' if out else 'address_free_exact_out_quotes'
                opposite = record[opposite_key][index]['response']['body']['quality']['candidateSearch']
                for side in ('estimate', 'bound', 'both'):
                    for field, value in (('strategy', opposite['strategy']), ('maxHops', 2),
                                         ('maxExpansions', 999), ('policyVersion', 'quote-search-policy/0'),
                                         ('maxSplits', 2)):
                        with self.subTest(mode=req['kind'], forward=forward, side=side, policy=field):
                            estimate = copy.deepcopy(args[-1])
                            changed = copy.deepcopy(row['bound'])
                            quote = changed['evidence']['body']['quote']
                            for name, body in (('estimate', estimate), ('bound', quote)):
                                if side in (name, 'both'):
                                    target = (body['searchPolicyLimits'] if field in ('policyVersion', 'maxSplits')
                                              else body['quality']['candidateSearch'])
                                    self.assertNotEqual(target[field], value)
                                    target[field] = value
                            changed['response']['body'] = quote
                            repack_http(changed['response'])
                            repack_http(changed['evidence'])
                            with self.assertRaises(VerificationError):
                                check_bound_cell(fixture, native, req, estimate, recorded=changed)
                for i in range(len(list(changes(row['bound']['evidence']['body'], out)))):
                    changed = copy.deepcopy(row['bound'])
                    proof = changed['evidence']['body']
                    target, field, value = list(changes(proof, out))[i]
                    with self.subTest(mode=req['kind'], forward=forward, changed=field):
                        self.assertNotEqual(target.get(field), value)
                        target[field] = value
                        # Rehash both response bodies and the changed nested commitments.
                        plan, quote = proof['execution_plan'], proof['quote']
                        plan['plan_hash'] = canonical({k: v for k, v in plan.items() if k != 'plan_hash'})
                        quote['planHash'] = quote['executionBinding']['planHash'] = plan['plan_hash']
                        quote['executionBindingHash'] = canonical(quote['executionBinding'])
                        changed['response']['body'] = quote
                        repack_http(changed['response'])
                        repack_http(changed['evidence'])
                        with self.assertRaises(VerificationError):
                            check_bound_cell(*args, recorded=changed)

    def test_cpmm(self):
        self.check_protocol('cpmm')

    def test_clmm(self):
        self.check_protocol('clmm')

    def test_orca(self):
        self.check_protocol('orca')

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import bsc_recent_follow as follow


def sample(generation):
    block = dict(chain_key='evm:56', hash='0x' + '5' * 64, number_or_slot=140000001, timestamp_ms=1700000000000)
    ref = dict(block=block, owner_service='chain-parser-go', online_generation=generation,
               journal_seq=generation + 2, canonical_epoch=1, scope_hash='scope')
    swap = dict(bank_block_number=block['number_or_slot'], bank_block_hash=block['hash'],
                bank_unix_timestamp=block['timestamp_ms'] // 1000, unlocked=True,
                factory_code_sha256=follow.CASE.factory['factory_code_sha256'])
    pool = dict(pool_id=follow.CASE.static_pool['id'], protocol='pancake-v2', chain_key='evm:56',
                v2=dict(swap=swap))
    snapshot = dict(reference=ref, pools=[pool], source='CURRENT_CHAIN_STATE')
    rows = [dict(request=dict(index=i), quote=dict(quoteId=f'{generation}-{i}', consumedIn='10',
                                                  grossBuyAmount='3')) for i in range(4)]
    return dict(snapshot=snapshot, view=f'view-{generation}', rows=rows)


class RecentFollowTest(unittest.TestCase):
    def test_window_checks_every_commit_and_receipt_fact(self):
        views = [sample(i) for i in range(1, 5)]
        swap = dict(tx_hash='0x' + '4' * 64, tx_index=7, log_index=19, amount0_in='1', amount1_in='0',
                    amount0_out='0', amount1_out='2', reserve0='101', reserve1='198')
        changes = [dict(swaps=[swap], changed=True), dict(swaps=[], changed=False)]
        units = []
        for i, view in enumerate(views[1:3], 1):
            snapshot = view['snapshot']
            ref = snapshot['reference']
            ref['online_generation'] = 1
            block = ref['block']
            block.update(parent_hash=views[i - 1]['snapshot']['reference']['block']['hash'],
                         hash='0x' + str(i) * 64, number_or_slot=140000001 + i)
            trades, syncs = follow._events(block, changes[i - 1]['swaps'])
            facts = dict(schema_version=1, decoder_version='evm-v2-swap/2' + ('+pair-liquidity/1' if i == 1 else ''),
                         blocks=[dict(block=block, swaps=trades, liquidity=syncs)], reverted_blocks=[])
            units.append(dict(reference=ref, kind='BLOCK_COMMIT', pools=snapshot['pools'], normalized_facts=facts))
        views[3]['snapshot']['reference']['block'] = deepcopy(views[2]['snapshot']['reference']['block'])
        follow.validate_window(views, changes, units)
        for path, value in [(('kind',), 'BASELINE'), (('reference', 'journal_seq'), 9),
                            (('normalized_facts', 'decoder_version'), 'bsc-pancake-swaps/1+pair-liquidity/1'),
                            (('normalized_facts', 'blocks', 0, 'swaps', 0, 'amount0_in'), '3'),
                            (('normalized_facts', 'blocks', 0, 'liquidity', 0, 'log_index'), 19),
                            (('normalized_facts', 'blocks', 0, 'liquidity', 0, 'amount1'), '0')]:
            bad = deepcopy(units)
            target = bad[0]
            for field in path[:-1]:
                target = target[field]
            target[path[-1]] = value
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, 'BSC_RECENT_(COMMIT|EVENTS)'):
                follow.validate_window(views, changes, bad)
        changes[0]['changed'] = False
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_ACTIVITY'):
            follow.validate_window(views, changes, units)
        changes[0]['changed'] = True
        views[1]['snapshot']['reference']['block']['parent_hash'] = 'wrong'
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_SUCCESSOR'):
            follow.validate_window(views, changes, units)

    def test_complete_proof_scope(self):
        urls = ['http://127.0.0.1:1234', 'http://localhost:2345']
        chain = follow.parser_chain(urls)
        self.assertTrue(chain['pancake_v2_state_proof'] and chain['pancake_v2_swap_state'])
        self.assertEqual(chain['block_integrity'], 'known-evm-native-commitments-v2')
        self.assertEqual(chain['confirmation_tag'], 'finalized')
        self.assertEqual(chain['proof_rpc_url'], urls[0])
        with self.assertRaisesRegex(ValueError, 'BSC_RECENT_SOURCES'):
            follow.parser_chain([urls[0], urls[0]])

    def test_swap_state_must_belong_to_the_finalized_block(self):
        snapshot = sample(1)['snapshot']
        block = snapshot['reference']['block']
        follow.validate_snapshot(snapshot, block)
        for key, value in [('bank_block_hash', '0x' + '6' * 64), ('bank_block_number', 140000000),
                           ('bank_unix_timestamp', 1700000001), ('unlocked', False), ('factory_code_sha256', '')]:
            changed = deepcopy(snapshot)
            changed['pools'][0]['v2']['swap'][key] = value
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'BSC_RECENT_BASELINE'):
                follow.validate_snapshot(changed, block)

    def test_restart_retains_amounts_and_renews_view_and_quotes(self):
        first, second = sample(1), sample(2)
        follow.validate_restart(first, second)
        for path, value in [(('snapshot', 'reference', 'online_generation'), 1),
                            (('snapshot', 'reference', 'journal_seq'), 3),
                            (('snapshot', 'pools', 0, 'v2', 'swap', 'unlocked'), False),
                            (('view',), first['view']), (('rows', 3, 'request', 'index'), 2),
                            (('rows', 0, 'quote', 'quoteId'), '1-0'),
                            (('rows', 2, 'quote', 'grossBuyAmount'), '4')]:
            changed = deepcopy(second)
            target = changed
            for k in path[:-1]:
                target = target[k]
            target[path[-1]] = value
            with self.subTest(path=path), self.assertRaisesRegex(ValueError, 'BSC_RECENT_'):
                follow.validate_restart(first, changed)

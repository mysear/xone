from copy import deepcopy
from pathlib import Path
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import base_active_follow as follow


class BaseActiveFollowTest(unittest.TestCase):
    def test_word_mode_requires_pinned_archive_or_explicit_capture(self):
        for flags in (['--cross-words'], ['--word-archive', 'path'], ['--cross-words', '--word-archive', 'path'],
                      ['--cross-words', '--capture-word-archive', 'path', '--word-sha256', 'f' * 64],
                      ['--cross-words', '--cross-ticks', '--capture-word-archive', 'path']):
            argv = ['follow', '--replay-directory', '.', '--out', 'unused', '--parser-bin', __file__,
                    '--router-bin', __file__, *flags]
            with self.subTest(flags=flags), patch.object(sys, 'argv', argv), patch('sys.stderr'), \
                    self.assertRaises(SystemExit) as failed:
                follow.main()
            self.assertEqual(failed.exception.code, 2)

    def test_witness_projection_is_exact_and_non_mutating(self):
        ticks = [dict(tick=t) for t in (-204900, -204800, -203500, -179300, -179200)]
        core = dict(tick=-203537, tick_spacing=100, ticks=ticks,
                    tick_words=[dict(word_pos=n) for n in (-9, -8, -7)])
        state = dict(core=core, ticks=[dict(t, initialized=True) for t in ticks], fee=255)
        snapshot = dict(reference=dict(identity=1), pools=[dict(slipstream_context=state)])
        original = deepcopy(snapshot)
        result = follow.central_word(snapshot)
        self.assertEqual(original, snapshot)
        self.assertEqual(result['reference'], snapshot['reference'])
        short = result['pools'][0]['slipstream_context']
        self.assertEqual(short['fee'], 255)
        self.assertEqual(short['core']['tick_words'], [dict(word_pos=-8)])
        self.assertEqual(short['core']['ticks'], ticks[1:-1])
        self.assertEqual(short['ticks'], state['ticks'][1:-1])
        core['tick_words'].pop()
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_WORD_SCOPE'):
            follow.central_word(snapshot)

    def test_owner_wait_stops_on_missing_input(self):
        missing = threading.Event()
        missing.set()
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_MISSING_RPC'):
            follow.baseline(None, None, None, {}, missing)

    def test_crossing_is_opt_in(self):
        with tempfile.TemporaryDirectory() as temp:
            for enabled in (False, True):
                out = Path(temp) / str(enabled)
                argv = ['follow', '--replay-directory', temp, '--out', str(out),
                        '--parser-bin', __file__, '--router-bin', __file__]
                if enabled:
                    argv.append('--cross-ticks')
                with patch.object(sys, 'argv', argv), patch.object(follow, 'run', return_value={}) as run:
                    follow.main()
                self.assertIs(run.call_args.kwargs['cross_ticks'], enabled)

    def test_static_proof_scope(self):
        pool = follow.static_pool()
        params = pool['slipstream_context']
        self.assertEqual(pool['id'], follow.CASE.new_pool)
        self.assertEqual((pool['token0'], pool['token1']), (follow.CASE.new_token, follow.CASE.base_token))
        self.assertEqual(params['expected_factory_code_sha256'], follow.CASE.factory['factory_code_sha256'])
        self.assertEqual(params['max_observations'], 4096)

    def test_refuse_changed_recording_before_starting_owner(self):
        with tempfile.TemporaryDirectory() as temp:
            (Path(temp) / 'recorded-rpc.json.gz').write_bytes(b'not the fixed archive')
            with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_RPC_DIGEST'):
                follow.inputs(Path(temp))

    def test_restart_fence_and_state(self):
        ref = dict(block=dict(hash='same'), scope_hash='scope', canonical_epoch=3, online_generation=1, journal_seq=3)
        previous = dict(reference=ref, pools=[dict(price=10)])
        current = dict(reference=dict(ref, online_generation=2, journal_seq=5), pools=deepcopy(previous['pools']))
        follow.verify_restart(previous, current)
        for key, value in (('block', dict(hash='different')), ('scope_hash', 'other'), ('canonical_epoch', 4),
                           ('online_generation', 1), ('journal_seq', 3)):
            with self.subTest(key=key), self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_RESTART'):
                follow.verify_restart(previous, dict(current, reference=dict(current['reference'], **{key: value})))
        current['pools'][0]['price'] = 11
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_RESTART'):
            follow.verify_restart(previous, current)

    def test_independent_swap_source(self):
        number, swap = follow.CASE.expected_slipstream_swaps[0]
        block = dict(number_or_slot=number, hash=follow.ACTIVE.current_hashes[1])
        state = swap['concentrated']
        values = [int(swap['amount0_in']), -int(swap['amount1_out']), int(state['sqrt_price_x96']),
                  int(state['liquidity']), state['tick']]
        log = dict(address=follow.CASE.new_pool, blockHash=block['hash'], blockNumber=hex(number),
                   transactionHash=swap['tx_hash'], transactionIndex=hex(swap['tx_index']),
                   logIndex=hex(swap['log_index']), removed=False, topics=[follow.SLIPSTREAM_SWAP, 'a', 'b'],
                   data='0x' + ''.join(n.to_bytes(32, 'big', signed=True).hex() for n in values))
        event = dict(swap, token0=follow.CASE.new_token, token1=follow.CASE.base_token, pool_id=follow.CASE.new_pool,
                     event_id=f"{follow.CASE.chain}/{block['hash']}/{swap['tx_index']}/{swap['log_index']}")
        unit = dict(reference=dict(block=block), normalized_facts=dict(blocks=[dict(swaps=[event])]))
        follow.verify_logs([log], unit)
        for bad in (dict(log, removed=True), dict(log, blockHash='other'), dict(log, address='other'),
                    dict(log, transactionIndex='0xf')):
            with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_LOG'):
                follow.verify_logs([bad], unit)
        with self.assertRaisesRegex(ValueError, 'BASE_ACTIVE_LOG_SWAPS'):
            follow.verify_logs([], unit)

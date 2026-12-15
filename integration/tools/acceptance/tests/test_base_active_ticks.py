from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from base_active_ticks import compute, scenarios


class ActiveTicksTest(unittest.TestCase):
    def setUp(self):
        # Four nearest initialized ticks on either side of the first archive price.
        nets = [20136430453141091, -5088646440470777, 14100264034403536, 18379742212897086,
                -17997843169342051, -1452810741882143, -8097352834622043, -13106604393064761]
        ticks = [dict(tick=-203900 + 100 * i, liquidity_net=str(net), liquidity_gross=str(abs(net)))
                 for i, net in enumerate(nets)]
        self.core = dict(tick=-203537, tick_spacing=100, liquidity='82521712175360379',
                         sqrt_price_x96='3015517305518848076321589', max_steps=8, ticks=ticks,
                         tick_words=[dict(word_pos=-8, bitmap=str(255 << 9))])
        self.pool = dict(slipstream_context=dict(core=self.core, ticks=[dict(t, initialized=True) for t in ticks]))

    def test_no_cross_matches_small_quotes(self):
        for zero, payment, output in ((True, 10**15, 1448283), (False, 10**6, 690120009662989)):
            result = compute(self.pool, 255, zero, True, payment)
            self.assertEqual((result['delivered'], result['crossed']), (output, 0))

    def test_boundary_atom_and_repeated_liquidity_changes(self):
        for zero in (True, False):
            for exact_in in (True, False):
                cases = scenarios(self.pool, 255, zero, exact_in)
                for label, expected in zip(('before', 'boundary', 'after', 'multi'), (0, 1, 1, 3)):
                    with self.subTest(zero=zero, exact_in=exact_in, label=label):
                        amount = cases[label]
                        result = compute(self.pool, 255, zero, exact_in, amount)
                        self.assertEqual(result['paid' if exact_in else 'delivered'], amount)
                        self.assertEqual(result['crossed'], expected)
                        steps = result['steps']
                        if label == 'after' and exact_in:
                            self.assertEqual((steps[-1]['fee_amount'], steps[-1]['delivered']), (1, 0))
                        for step, following in zip(steps, steps[1:]):
                            self.assertEqual(step['sqrt_after'], following['sqrt_before'])
                            self.assertEqual(step['liquidity_after'], following['liquidity'])
                        if label == 'multi':
                            ticks = self.core['ticks'][1:4] if zero else self.core['ticks'][4:7]
                            net = sum(int(t['liquidity_net']) for t in ticks)
                            self.assertEqual(steps[-1]['liquidity'], 82521712175360379 + (-net if zero else net))

    def test_exhausted_word_and_budget(self):
        amount = scenarios(self.pool, 255, True, True)['multi']
        with self.assertRaisesRegex(ValueError, 'BASE_TICK_COVERAGE'):
            compute(self.pool, 255, True, True, amount * 100)
        self.core['max_steps'] = 3
        with self.assertRaisesRegex(ValueError, 'BASE_TICK_STEPS'):
            compute(self.pool, 255, True, True, amount)

    def test_missing_tick_or_wrong_liquidity(self):
        self.core['ticks'][3]['liquidity_net'] = '0'
        with self.assertRaisesRegex(ValueError, 'BASE_TICK_STATE'):
            compute(self.pool, 255, True, True, 10**15)
        del self.core['ticks'][3]
        with self.assertRaisesRegex(ValueError, 'BASE_TICK_BITMAP'):
            scenarios(self.pool, 255, True, True)

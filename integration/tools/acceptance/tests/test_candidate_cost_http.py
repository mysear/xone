from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from candidate_cost_http import boundary_ttl_ms


class BoundaryDeadlineTests(unittest.TestCase):
    def test_switch_only_when_default_deadline_can_hit_zero(self):
        rollover = 1_800_000_000 // 256 * 256
        for remaining, expected in ((-1, 60_000), (0, 160_000), (1, 160_000),
                                    (90, 160_000), (91, 60_000)):
            self.assertEqual(boundary_ttl_ms(rollover - 60 - remaining), expected)

    def test_constant_calldata_byte_cost_for_all_start_seconds(self):
        for now in range(0x6affff00, 0x6b000000):
            ttl_ms = boundary_ttl_ms(now)
            self.assertIn(ttl_ms, (60_000, 160_000))
            expires = now + ttl_ms // 1000
            deadlines = range(expires, expires + 91)
            self.assertTrue(all(second % 256 for second in deadlines))
            self.assertEqual(len({second.to_bytes(32, 'big').count(0) for second in deadlines}), 1)

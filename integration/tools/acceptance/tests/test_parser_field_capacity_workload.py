"""Check live-tip, archived Unit, Router, and isolation window joins."""

from copy import deepcopy
from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from parser_field_capacity_workload import LABEL, NS_PER_MS, verify_capacity_workload
from parser_field_router import snapshot_key
from parser_field_writer import SCOPE as CHECKPOINT_SCOPE
from parser_field_zone import SCOPE as ZONE_SCOPE


UTC_NS = 1_770_000_000_000 * NS_PER_MS
TOPIC_ID = '123456789abcdef0123456789abcdef0'
WRITER_EPOCH = 4


def time_ns(offset_ms):
    return UTC_NS + offset_ms * NS_PER_MS


def bounds(start, end):
    return [time_ns(start), time_ns(end)]


def unit(index, previous=None, *, chain='evm:8453', kind='BLOCK_COMMIT', same_block=False):
    solana = chain.startswith('solana:')
    generation = previous['reference']['online_generation'] if previous else 0
    old_block = previous['reference']['block'] if previous else None
    block_id = '1' * 31 + str(index + 2) if solana else f'0x{index + 181:064x}'
    parent = old_block['hash'] if old_block else '1' * 32 if solana else '0x' + '1' * 64
    number = old_block['number_or_slot'] + (2 if solana else 1) if old_block else 100
    block = dict(chain_key=chain, hash=block_id, parent_hash=parent,
                 number_or_slot=number, timestamp_ms=1_770_000_000_000 + index)
    ref = dict(block=deepcopy(old_block) if same_block else block, journal_seq=10 + index,
               writer_epoch=WRITER_EPOCH, canonical_epoch=2, online_generation=generation + (kind == 'ONLINE_BASELINE_COMMIT'))
    return dict(reference=ref, unit_kind=kind, begin_offset=40 + index * 4, next_offset=43 + index * 4,
                unit_sha256=f'{index + 1:064x}', producer_id=15, producer_epoch=2)


def tip(row, start, end):
    return dict({key: deepcopy(value) for key, value in row.items() if key not in ('producer_id', 'producer_epoch')},
                version=2, scope=CHECKPOINT_SCOPE, partition=0, topic_id=TOPIC_ID, topic_sha256='b' * 64,
                holder_sha256='a' * 64, started=time_ns(start), ended=time_ns(end))


def sample(row, at):
    reference = deepcopy(row['reference'])
    return dict(started=time_ns(at), ended=time_ns(at + 20), ready=True, topic_id=TOPIC_ID, offset=row['next_offset'],
                reference=reference, key=snapshot_key(reference))


class FieldCapacityWorkloadTests(unittest.TestCase):
    def setUp(self):
        self.fault = dict(scope=ZONE_SCOPE, zone_fault_execution_verified=True, observer_clock_uncertainty_ns=10 * NS_PER_MS,
                          observation_unix_ns={'isolated': bounds(1_000, 1_100), 'held': bounds(9_000, 9_100)})
        self.policy = dict(min_isolated_duration_ms=2_500, min_canonical_commits=3,
                           min_canonical_commits_per_minute=52, max_router_sample_gap_ms=1_300)
        self.make_window()

    def make_window(self, *, chain='evm:8453', repeated_baseline=False):
        rows = [unit(0, chain=chain, kind='ONLINE_BASELINE_COMMIT')]
        for index in (1, 2, 3):
            repeat = repeated_baseline and index == 2
            kind = 'ONLINE_BASELINE_COMMIT' if chain.startswith('solana:') or repeat else 'BLOCK_COMMIT'
            rows.append(unit(index, rows[-1], chain=chain, kind=kind, same_block=repeat))
        self.units = rows
        self.tips = {'opening': tip(rows[0], 1_800, 1_900), 'closing': tip(rows[-1], 5_100, 5_200)}
        self.samples = [sample(row, offset) for row, offset in zip(rows, (2_000, 3_000, 4_000, 5_000), strict=True)]

    def verify(self):
        return verify_capacity_workload(self.fault, self.samples, self.units, self.policy,
                                        writer_epoch=WRITER_EPOCH, topic_id=TOPIC_ID, tips=self.tips)

    def test_exact_live_tips_bracket_observed_canonical_commits(self):
        self.samples.insert(1, sample(self.units[0], 2_400))
        result = self.verify()
        self.assertEqual(result['verdict'], 'PASS')
        self.assertEqual(result['isolation_interval_unix_ns'], bounds(1_110, 8_990))
        self.assertEqual(result['workload_interval_unix_ns'], bounds(2_020, 5_000))
        self.assertEqual(result['workload_outer_interval_unix_ns'], bounds(1_800, 5_200))
        self.assertEqual(result['canonical_commits'], 3)
        self.assertEqual(result['canonical_commits_per_minute_lower_bound'], 52)
        self.assertEqual(result['matched_router_samples'], 5)

    def test_late_or_legacy_tips_cannot_attest_work(self):
        self.tips['opening']['version'] = 1
        with self.assertRaisesRegex(ValueError, LABEL + '_TAIL_TIP$'):
            self.verify()
        self.tips['opening']['version'] = 2
        self.tips['closing']['ended'] = time_ns(9_000)
        with self.assertRaisesRegex(ValueError, LABEL + '_TAIL_TIP$'):
            self.verify()

    def test_tip_exact_bytes_and_router_physical_topic_are_required(self):
        self.tips['closing']['unit_sha256'] = 'c' * 64
        with self.assertRaisesRegex(ValueError, LABEL + '_TAIL_TIP_JOURNAL$'):
            self.verify()
        self.tips['closing']['unit_sha256'] = self.units[-1]['unit_sha256']
        self.samples[-1]['topic_id'] = 'e' * 32
        with self.assertRaisesRegex(ValueError, LABEL + '_ROUTER_CLOSING_TIP$'):
            self.verify()

    def test_router_unavailable_sample_and_unsampled_internal_gap_fail(self):
        row = self.samples[1]
        self.samples[1] = dict(started=row['started'], ended=row['ended'], ready=False)
        with self.assertRaisesRegex(ValueError, LABEL + '_ROUTER_NOT_READY$'):
            self.verify()
        del self.samples[1]
        with self.assertRaisesRegex(ValueError, LABEL + '_ROUTER_SAMPLE_GAP$'):
            self.verify()

    def test_weak_measured_rate_and_republication_fail_approved_budget(self):
        self.policy['min_canonical_commits_per_minute'] = 53
        result = self.verify()
        self.assertEqual(result['verdict'], 'FAIL')
        self.assertEqual(result['checks'], {'canonical_count': True, 'canonical_rate': False})
        self.make_window(repeated_baseline=True)
        result = self.verify()
        self.assertEqual(result['canonical_commits'], 2)
        self.assertEqual(result['checks'], {'canonical_count': False, 'canonical_rate': False})

    def test_rust_finalized_child_bank_counts_even_when_parent_slots_are_skipped(self):
        self.make_window(chain='solana:mainnet-beta')
        self.assertEqual(self.verify()['canonical_commits'], 3)
        self.units[1]['reference']['block']['parent_hash'] = '1' * 32
        self.samples[1] = sample(self.units[1], 3_000)
        with self.assertRaisesRegex(ValueError, LABEL + '_CANONICAL_PARENT$'):
            self.verify()

    def test_clock_uncertainty_cannot_be_used_as_measured_duration(self):
        self.policy['min_isolated_duration_ms'] = 3_000
        with self.assertRaisesRegex(ValueError, LABEL + '_DURATION$'):
            self.verify()

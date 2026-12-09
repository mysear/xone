from copy import deepcopy
import os
from pathlib import Path
import sys
import tempfile
import unittest


TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
from parser_cgroup_capacity import INITIAL_CGROUP_NS, NS_PER_MS, SCOPE, container_leaf, verify_cgroup_capacity
from parser_runtime_receipt import SCOPE as RUNTIME_SCOPE
from test_parser_build_manifest import manifest
from test_parser_runtime_receipt import artifact


START = 1_800_000_000_000_000_000
ROLE = 'dex-router'
PID = 51
CONTAINER_ID = 'a' * 64


def wall(ms):
    return START + ms * NS_PER_MS


def counters(usage, periods=0, throttled=0):
    return (f'usage_usec {usage}\nuser_usec {usage}\nsystem_usec 0\ncore_sched.force_idle_usec 0\nnr_periods {periods}\n'
            f'nr_throttled {throttled}\nthrottled_usec {100 * throttled}\n')


def memory_events(*, high=0, maximum=0, oom=0, killed=0):
    return f'low 0\nhigh {high}\nmax {maximum}\noom {oom}\noom_kill {killed}\noom_group_kill 0\n'


def group(usage, *, quota=None, cpus=None, memory=None, periods=0, throttled=0):
    current, hard, high = (None, None, None) if memory is None else memory
    return {'cpu.stat': counters(usage, periods, throttled), 'cpu.max': quota, 'cpuset.cpus.effective': cpus,
            'memory.current': current, 'memory.max': hard, 'memory.high': high,
            'memory.events': memory_events() if memory is not None else None}


class ParserCgroupCapacityTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.path = Path(self.directory.name) / 'cgroup.json'
        self.candidate = manifest()
        self.candidate['build']['platform'] = {'system': 'linux', 'machine': 'x86_64'}
        self.candidate['build']['rust_profile'] = 'release'
        self.manifest_sha256 = artifact(Path(self.directory.name) / 'manifest.json', self.candidate)
        self.runtime = self.receipt(-103, -100), self.receipt(500, 501)
        self.window = [wall(20), wall(285)]
        self.policy = dict(min_samples=4, max_sample_gap_ms=115, max_cpu_usage_bps=4000, max_cpu_throttle_bps=1000,
                           max_memory_usage_bps=8000, clock_uncertainty_ms=1)
        self.capture = dict(version=1, scope=SCOPE, runtime_start=self.receipt(-90, -80), runtime_end=self.receipt(400, 401),
                            cgroup=dict(path='/workloads/parser.scope', mount_id=27, device=[0, 33],
                                        namespace_inode=INITIAL_CGROUP_NS, inodes=[1, 40, 80]), samples=[])
        for i in range(4):
            first = i * 100
            self.capture['samples'].append(dict(
                started_ns=first * NS_PER_MS, finished_ns=(first + 10) * NS_PER_MS,
                started_unix_ns=wall(first), finished_unix_ns=wall(first + 10), leaf_procs=f'{PID}\n', levels=[
                    group(i * 100_000, cpus='0-3\n'),
                    group(i * 15_000, quota='50000 100000\n', cpus='0-3\n',
                          memory=('450\n', '1000\n', '800\n'), periods=i * 10, throttled=i),
                    group(i * 10_000, quota='100000 100000\n', cpus='1\n', memory=('420\n', 'max\n', '600\n'),
                          periods=i * 10),
                ]))

    def receipt(self, before, after):
        return dict(version=1, scope=RUNTIME_SCOPE, manifest_sha256=self.manifest_sha256,
                    source_commit=self.candidate['source']['commit'], role=ROLE,
                    executable={key: self.candidate['artifacts'][ROLE][key] for key in ('sha256', 'size_bytes')},
                    machine='x86_64', listener=dict(address='127.0.0.1', port=8093),
                    process=dict(pid=PID, boot_id='01234567-89ab-cdef-0123-456789abcdef', start_ticks=100,
                                 network_namespace=42, pid_namespace=7, namespace_pid=PID, socket_inode=17),
                    observation_unix_ns=[wall(before), wall(after)])

    def verify(self, *, pin=None, container_id=None):
        actual_pin = artifact(self.path, self.capture)
        return verify_cgroup_capacity(self.path, pin or actual_pin, self.candidate, self.manifest_sha256,
                                      self.runtime, self.window, self.policy, expected_container_id=container_id)

    def use_container_capture(self, role):
        self.capture['version'] = 2
        self.capture['cgroup'].update(path=f'/workloads/cri-containerd-{CONTAINER_ID}.scope', container_id=CONTAINER_ID)
        for receipt in (*self.runtime, self.capture['runtime_start'], self.capture['runtime_end']):
            receipt.update(role=role, executable={key: self.candidate['artifacts'][role][key]
                                                  for key in ('sha256', 'size_bytes')})
            receipt['process']['namespace_pid'] = 1
            if role == 'dex-router':
                receipt.update(version=2, container_id=CONTAINER_ID)
        for sample in self.capture['samples']:
            sample.update(leaf_procs_after=f'{PID}\n', leaf_pid_namespaces=[[[PID, 7]], [[PID, 7]]])

    def test_finite_limits_from_visible_hierarchy_and_conservative_usage(self):
        report = self.verify()
        self.assertEqual(report['verdict'], 'PASS')
        self.assertEqual(report['sample_count'], 4)
        self.assertEqual(report['effective_cpu_cores'], {'numerator': 1, 'denominator': 2})
        self.assertEqual(report['effective_memory_max_bytes'], 1000)
        self.assertEqual(report['effective_memory_pressure_bytes'], 600)
        self.assertEqual(report['observed_peaks']['cpu_usage_bps'], 3334)
        self.assertEqual(report['observed_peaks']['cpu_throttle_bps'], 1000)
        self.assertEqual(report['observed_peaks']['memory_usage_bps'], 7000)

    def test_effective_ancestor_cpuset_and_oom_pressure_events(self):
        for index, sample in enumerate(self.capture['samples']):
            parent, leaf = sample['levels'][1:]
            parent['cpuset.cpus.effective'] = '0\n'
            parent['cpu.max'] = '400000 100000\n'
            parent['cpu.stat'] = counters(index * 70_000, index * 10, index)
            leaf['cpuset.cpus.effective'] = '0\n'
            leaf['memory.events'] = memory_events(high=index, maximum=index, oom=index, killed=index)
        report = self.verify()
        self.assertEqual(report['verdict'], 'FAIL')
        self.assertEqual(report['observed_peaks']['cpu_usage_bps'], 7778)
        self.assertEqual(report['oom_event_deltas']['oom_kill'], 3)
        self.assertEqual(report['memory_pressure_event_deltas'], {'high': 3, 'max': 3})
        self.assertEqual(report['violated_limits'], ['cpu_usage_bps', 'oom', 'memory_pressure'])

    def test_rejects_wrong_pid_runtime_and_overview_hash(self):
        with self.assertRaisesRegex(ValueError, 'evidence size or SHA-256 mismatch'):
            self.verify(pin='0' * 64)
        self.capture['runtime_end']['process']['start_ticks'] += 1
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_RUNTIME_BINDING$'):
            self.verify()

    def test_rejects_shared_leaf_hidden_hierarchy_and_changed_limits(self):
        original = deepcopy(self.capture)
        self.capture['samples'][1]['leaf_procs'] += '52\n'
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_SAMPLE$'):
            self.verify()
        self.capture = deepcopy(original)
        self.capture['cgroup']['namespace_inode'] += 1
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_HIERARCHY$'):
            self.verify()
        self.capture = original
        self.capture['samples'][1]['levels'][1]['cpu.max'] = '100000 100000\n'
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_LIMITS_CHANGED$'):
            self.verify()

    def test_kubernetes_parser_counts_probe_processes_and_requires_independent_container_match(self):
        self.use_container_capture('go-parser')
        sample = self.capture['samples'][1]
        # The probe runs inside the Parser container and exits during the observation.
        sample['leaf_procs'] = f'52\n{PID}\n53\n'
        sample['leaf_pid_namespaces'][0] += [[52, 7], [53, 7]]
        report = self.verify(container_id=CONTAINER_ID)
        self.assertEqual((report['version'], report['verdict'], report['container_id']), (2, 'PASS', CONTAINER_ID))
        self.assertEqual(report['observed_peaks']['cpu_usage_bps'], 3334)
        for independent_id in (None, 'b' * 64):
            with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_IDENTITY$'):
                self.verify(container_id=independent_id)
        sample['leaf_pid_namespaces'][0][1][1] = 9
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_PID_NAMESPACE$'):
            self.verify(container_id=CONTAINER_ID)
        sample['leaf_procs_after'] = '52\n'
        sample['leaf_pid_namespaces'][0][1][1] = 7
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_MEMBERSHIP$'):
            self.verify(container_id=CONTAINER_ID)

    def test_kubernetes_router_requires_router_runtime_v2_and_exact_recognized_cri_leaf(self):
        self.use_container_capture('dex-router')
        self.assertEqual(self.verify(container_id=CONTAINER_ID)['verdict'], 'PASS')
        self.capture['cgroup']['path'] = f'/workloads/unrelated-{CONTAINER_ID}.scope'
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_IDENTITY$'):
            self.verify(container_id=CONTAINER_ID)
        self.capture['cgroup']['path'] = f'/workloads/cri-containerd-{CONTAINER_ID}.scope'
        self.runtime[1]['container_id'] = 'b' * 64
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_IDENTITY$'):
            self.verify(container_id=CONTAINER_ID)

    def test_leaf_reader_accepts_probe_in_same_namespace_and_rejects_other_namespace_or_subtree(self):
        root = Path(self.directory.name)
        proc, leaf = root / 'proc', root / 'cgroup'
        leaf.mkdir()
        (leaf / 'cgroup.type').write_text('domain\n')
        (leaf / 'cgroup.procs').write_text(f'52\n{PID}\n')
        descriptor = os.open(leaf, os.O_RDONLY | os.O_DIRECTORY)
        self.addCleanup(os.close, descriptor)
        owner_ns, probe_ns = (proc / str(number) / 'ns/pid' for number in (PID, 52))
        owner_ns.parent.mkdir(parents=True)
        owner_ns.touch()
        probe_ns.parent.mkdir(parents=True)
        probe_ns.hardlink_to(owner_ns)
        inode = owner_ns.stat().st_ino
        _, namespaces = container_leaf(descriptor, proc, PID, inode)
        self.assertEqual(namespaces, [[PID, inode], [52, inode]])
        probe_ns.unlink()
        probe_ns.touch()
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_CONTAINER_PID_NAMESPACE$'):
            container_leaf(descriptor, proc, PID, inode)
        (leaf / 'child-cgroup').mkdir()
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_DEDICATED_LEAF$'):
            container_leaf(descriptor, proc, PID, inode)

    def test_rejects_counter_rollback_and_records_missing_coverage(self):
        self.policy['max_sample_gap_ms'] = 105
        self.assertEqual(self.verify()['reason'], 'FIELD_CGROUP_SAMPLE_SPACING')
        self.policy['max_sample_gap_ms'] = 115
        self.window[1] = wall(302)
        self.assertEqual(self.verify()['reason'], 'FIELD_CGROUP_WINDOW_UNPROVEN')
        self.window[1] = wall(285)
        self.capture['samples'][2]['levels'][-1]['cpu.stat'] = counters(0)
        with self.assertRaisesRegex(ValueError, '^FIELD_CGROUP_COUNTER_REGRESSION$'):
            self.verify()

    def test_unlimited_or_unstable_clock_cannot_qualify(self):
        for sample in self.capture['samples']:
            sample['levels'][1]['memory.max'] = 'max\n'
        self.assertEqual(self.verify()['reason'], 'FIELD_CGROUP_EFFECTIVE_LIMITS_UNAVAILABLE')
        self.capture['samples'][2]['finished_unix_ns'] = wall(199)
        self.assertEqual(self.verify()['reason'], 'FIELD_CGROUP_WINDOW_UNPROVEN')


if __name__ == '__main__':
    unittest.main()

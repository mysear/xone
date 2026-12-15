"""Replay site Bank exchange lock evidence against independently pinned placement."""

from copy import deepcopy
from importlib.util import module_from_spec, spec_from_file_location
from itertools import permutations
from pathlib import Path, PurePosixPath

from parser_field_evidence import digest, fields, matches, require, uint
from parser_field_sampler import MAX_POLICY_BYTES, pinned_json
from parser_field_placement import absolute_path, identifier
from parser_solana_exporter_runtime import SITE_SCOPE as EXPORTER_RUNTIME_SCOPE, credentials_match_actor


SCOPE = 'STAGE1_SOLANA_BANK_RWX'
DESIGN_SCOPE = 'solana_bank_exchange_cross_node_locks_and_physical_storage'
CHAIN = 'solana:mainnet-beta'
ROLES = ('parser-a', 'parser-b', 'exporter')
SOURCES = ('primary', 'backup')
NODE_KEYS = ('node_name', 'node_uid', 'provider_id', 'boot_id', 'region', 'zone')
MAX_REPORT = 2 << 20
NS_PER_MS = 1_000_000
APPROVAL = {'version', 'scope', 'manifest_sha256', 'targets_sha256', 'case', 'event_id', 'capture_sha256',
            'rwx_plan', 'lock_report', 'kubernetes', 'provider', 'preflight_window_unix_ns', 'clock_uncertainty_ms',
            'source_transition_approval_sha256', 'exporters'}


def approved_path(root, entry):
    require(fields(entry, {'path', 'sha256'}) and isinstance(entry['path'], str) and digest(entry['sha256']),
            'STAGE1_SOLANA_RWX_INPUT')
    path = PurePosixPath(entry['path'])
    require(path.parts and not path.is_absolute() and '..' not in path.parts, 'STAGE1_SOLANA_RWX_INPUT_PATH')
    return root / path


def interval(value):
    require(isinstance(value, list) and len(value) == 2 and uint(value[0], 1) and uint(value[1], value[0] + 1),
            'STAGE1_SOLANA_RWX_WINDOW')
    return value


def collector_module():
    path = Path(__file__).resolve().parents[3] / 'deploy/solana/verify_bank_rwx.py'
    spec = spec_from_file_location('_solana_rwx_collector', path)
    module = module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Transcript:
    def __init__(self, row, clock):
        self.events = row['events']
        require(isinstance(self.events, list) and 1 <= len(self.events) <= 250, 'STAGE1_SOLANA_RWX_EVENTS')
        self.tokens = set()
        self.inodes = {}
        self.roots = {}
        self.index = 0
        low, high = clock
        previous = low
        for event in self.events:
            require(fields(event, {'actor', 'operation', 'args', 'started_ns', 'finished_ns', 'response'})
                    and uint(event['started_ns'], previous) and uint(event['finished_ns'], event['started_ns'], high)
                    and event['finished_ns'] - event['started_ns'] <= row['timeout_seconds'] * 1_000_000_000,
                    'STAGE1_SOLANA_RWX_EVENT_ORDER')
            previous = event['finished_ns']

    def expect_after(self, previous, error):
        require(self.index < len(self.events), 'STAGE1_SOLANA_RWX_SHORT_TRANSCRIPT')
        require(self.events[self.index]['started_ns'] >= previous, error)

    def token(self, width):
        require(width == 32 and self.index < len(self.events), 'STAGE1_SOLANA_RWX_NONCE')
        event = self.events[self.index]
        token = event['args'].get({'hold': 'nonce', 'update': 'value'}.get(event['operation']))
        require(digest(token) and token not in self.tokens, 'STAGE1_SOLANA_RWX_NONCE')
        self.tokens.add(token)
        return token

    def ask(self, role, operation, **args):
        require(self.index < len(self.events), 'STAGE1_SOLANA_RWX_SHORT_TRANSCRIPT')
        event = self.events[self.index]
        require((event['actor'], event['operation'], event['args']) == (role, operation, args),
                'STAGE1_SOLANA_RWX_EVENT_REQUEST')
        self.index += 1
        reply = event['response']
        require(fields(reply, {'ok', 'result'}) and reply['ok'] is True and isinstance(reply['result'], dict),
                'STAGE1_SOLANA_RWX_EVENT_RESPONSE')
        result = reply['result']
        if operation == 'configure':
            root = result['probe_root_inode']
            require(isinstance(root, list) and len(root) == 2 and all(uint(n) for n in root),
                    'STAGE1_SOLANA_RWX_ACTOR_MOUNT')
            # Only compare file identities for the same kernel and the same
            # open probe directory. Other clients may use different st_dev.
            self.roots[role] = (result['boot_id'], *root)
        elif operation not in ('attest', 'cleanup'):
            if operation == 'detach':
                require(fields(result, {'inode', 'sha256', 'held'}) and result['held'] is None,
                        'STAGE1_SOLANA_RWX_DETACH')
            inode = result.get('inode')
            require(isinstance(inode, list) and len(inode) == 2 and uint(inode[0]) and uint(inode[1], 1)
                    and self.inodes.setdefault(self.roots[role], inode) == inode, 'STAGE1_SOLANA_RWX_PROBE_INODE')
        return result


class ReplayPeer:
    def __init__(self, transcript, actor):
        self.transcript, self.actor = transcript, actor

    def ask(self, operation, **args):
        return self.transcript.ask(self.actor, operation, **args)

    def close(self):
        pass


def verify_observation(report, approval, case):
    clock = report['observation']
    require(fields(clock, {'started_unix_ns', 'ended_unix_ns', 'started_monotonic_ns', 'ended_monotonic_ns'}),
            'STAGE1_SOLANA_RWX_OBSERVATION')
    start, end = interval([clock['started_unix_ns'], clock['ended_unix_ns']])
    first, last = interval([clock['started_monotonic_ns'], clock['ended_monotonic_ns']])
    low, high = interval(approval['preflight_window_unix_ns'])
    margin = approval['clock_uncertainty_ms'] * NS_PER_MS
    require(low <= start - margin <= end + margin <= high
            and end + margin <= case['observation_window']['start_unix_ms'] * NS_PER_MS
            and abs((end - start) - (last - first)) <= 2 * margin + NS_PER_MS, 'STAGE1_SOLANA_RWX_OBSERVATION_WINDOW')
    return (first, last), (start - margin, end + margin)


def replay_locks(plan_path, plan_pin, report, clock):
    collector = collector_module()
    plan = collector.read_plan(plan_path, plan_pin)
    require(plan['scope'] == 'site' and fields(report['volumes'], set(SOURCES)), 'STAGE1_SOLANA_RWX_SITE_PLAN')
    transcripts, peers = {}, {}
    last = clock[0]
    for source in SOURCES:
        row, approved = report['volumes'][source], plan['volumes'][source]
        require(fields(row, {'volume_id', 'name', 'timeout_seconds', 'events', 'pairs', 'removed',
                             'actor_observations', 'actors'}) and row['volume_id'] == approved['volume_id']
                and collector.PROBE.fullmatch(row['name']) and uint(row['timeout_seconds'], 1, 20)
                and row['removed'] is True and fields(row['actor_observations'], set(ROLES)),
                'STAGE1_SOLANA_RWX_VOLUME_REPORT')
        actors = approved['actors']
        require(row['actors'] == {role: {k: v for k, v in actor.items() if k != 'command'}
                                  for role, actor in actors.items()}, 'STAGE1_SOLANA_RWX_ACTORS')
        transcript = transcripts[source] = Transcript(row, clock)
        peers[source] = {role: ReplayPeer(transcript, role) for role in ROLES}
        transcript.expect_after(last, 'STAGE1_SOLANA_RWX_CONFIGURE_ORDER')
        for role in ROLES:
            actor = actors[role]
            result = transcript.ask(role, 'configure', manifest_dir=actor['manifest_dir'],
                                    probe_dir=actor['probe_dir'], name=row['name'], gid=approved['gid'])
            require(result == row['actor_observations'][role] and result['boot_id'] == actor['boot_id']
                    and result['uid'] == actor['uid'] and result['manifest_gid'] == approved['gid']
                    and approved['gid'] in result['groups']
                    and all(uint(result[key], 0, 0o7777) and result[key] & 0o2070 == 0o2070
                            for key in ('manifest_mode', 'probe_root_mode'))
                    and result['manifest_inode'] != result['probe_root_inode'], 'STAGE1_SOLANA_RWX_ACTOR_MOUNT')
        last = transcript.events[transcript.index - 1]['finished_ns']
    require(report['volumes']['primary']['name'] != report['volumes']['backup']['name'], 'STAGE1_SOLANA_RWX_PROBE_REUSED')
    collector.check_volume_aliases(report['volumes'])
    for source in SOURCES:
        for exchange in SOURCES:
            transcript = transcripts[exchange]
            for role in ROLES:
                transcript.expect_after(last, 'STAGE1_SOLANA_RWX_PREFLIGHT_ORDER')
                require(transcript.ask(role, 'attest') == report['volumes'][exchange]['actor_observations'][role],
                        'STAGE1_SOLANA_RWX_MOUNT_CHANGED')
                last = transcript.events[transcript.index - 1]['finished_ns']
        approved, row, transcript = plan['volumes'][source], report['volumes'][source], transcripts[source]
        transcript.expect_after(last, 'STAGE1_SOLANA_RWX_PROBE_ORDER')
        replayed = dict(pairs=[], removed=False)
        collector.exercise(approved['actors'], peers[source], replayed, token=transcript.token)
        require(replayed == {key: row[key] for key in ('removed', 'pairs')}, 'STAGE1_SOLANA_RWX_PAIRS')
        last = transcript.events[transcript.index - 1]['finished_ns']
    require(all(t.index == len(t.events) for t in transcripts.values()), 'STAGE1_SOLANA_RWX_TRAILING_EVENTS')
    return plan


def kube_objects(document, collection, kind, namespaced=False):
    rows = document[collection]
    require(isinstance(rows, list) and 0 < len(rows) <= 64, 'STAGE1_SOLANA_RWX_KUBE_INVENTORY')
    objects, uids = {}, set()
    for row in rows:
        meta = row['metadata']
        name = (meta['namespace'], meta['name']) if namespaced else meta['name']
        require(row['kind'] == kind and identifier(meta['uid']) and name not in objects and meta['uid'] not in uids,
                'STAGE1_SOLANA_RWX_KUBE_OBJECT')
        objects[name] = row
        uids.add(meta['uid'])
    return objects


def enclosing_path(base, *paths):
    return absolute_path(base) and all(absolute_path(path) and PurePosixPath(path).is_relative_to(base) for path in paths)


def verify_pod_mount(pod, actor, pvc, mount_path, uid, gid, *, exchange_dirs):
    require(pod['metadata']['uid'] == actor['pod_uid'] and pod['spec']['nodeName'] == actor['node_name']
            and pod['metadata']['namespace'] == pvc['metadata']['namespace'] and pod['status']['phase'] == 'Running',
            'STAGE1_SOLANA_RWX_POD_BINDING')
    volumes = [volume for volume in pod['spec']['volumes']
               if volume.get('persistentVolumeClaim', {}).get('claimName') == pvc['metadata']['name']
               and not volume['persistentVolumeClaim'].get('readOnly', False)]
    containers = [container for container in pod['spec']['containers'] if container['name'] == actor['container']]
    require(len(volumes) == len(containers) == 1, 'STAGE1_SOLANA_RWX_POD_VOLUME')
    container = containers[0]
    mounts = [mount for mount in container['volumeMounts'] if mount['name'] == volumes[0]['name']
              and mount['mountPath'] == mount_path and not mount.get('readOnly', False)]
    require(len(mounts) == 1 and not mounts[0].get('subPath') and not mounts[0].get('subPathExpr'),
            'STAGE1_SOLANA_RWX_POD_MOUNT')
    # A nested mount can hide the shared manifests or just their retention locks.
    for other in container['volumeMounts']:
        if other is mounts[0]:
            continue
        require(isinstance(other['mountPath'], str), 'STAGE1_SOLANA_RWX_POD_MOUNT')
        path = PurePosixPath(other['mountPath'])
        require(absolute_path(str(path)), 'STAGE1_SOLANA_RWX_POD_MOUNT')
        if path.is_relative_to(mount_path):
            require(not any(path.is_relative_to(directory) or PurePosixPath(directory).is_relative_to(path)
                            for directory in exchange_dirs), 'STAGE1_SOLANA_RWX_MOUNT_SHADOWED')
    pod_security = pod['spec'].get('securityContext', {})
    container_security = container.get('securityContext', {})
    effective_uid = container_security.get('runAsUser', pod_security.get('runAsUser'))
    effective_gid = container_security.get('runAsGroup', pod_security.get('runAsGroup'))
    supplemental = pod_security.get('supplementalGroups', [])
    require(uint(effective_uid) and effective_uid == uid and isinstance(supplemental, list)
            and all(uint(group) for group in supplemental)
            and any(uint(group) and group == gid for group in [effective_gid, pod_security.get('fsGroup'), *supplemental]),
            'STAGE1_SOLANA_RWX_POD_EXECUTION_IDENTITY')
    statuses = [status for status in pod['status']['containerStatuses'] if status['name'] == actor['container']]
    require(len(statuses) == 1 and isinstance(statuses[0]['state'].get('running'), dict)
            and matches(r'[a-z][a-z0-9-]*://[a-f0-9]{64}', statuses[0]['containerID']), 'STAGE1_SOLANA_RWX_POD_RUNNING_CONTAINER')
    return statuses[0]


def exporter_tips(source_transition, approval, case):
    require(source_transition['manifest_sha256'] == approval['manifest_sha256']
            and source_transition['targets_sha256'] == approval['targets_sha256']
            and source_transition['approval_sha256'] == approval['source_transition_approval_sha256']
            and source_transition['chain_key'] == CHAIN, 'STAGE1_SOLANA_RWX_SOURCE_BINDING')
    checkpoints = source_transition['checkpoints']

    def identity(tip):
        source = tip['source']
        require(tip['topic_id'] == case['router_handoff']['kafka_topic_id']
                and tip['topic_sha256'] == case['router_handoff']['kafka_topic_sha256']
                and identifier(source['source_id']) and digest(tip['endpoint_sha256']), 'STAGE1_SOLANA_RWX_SOURCE_TIP')
        return source['source_id'], tip['endpoint_sha256']

    first, backup, continued = (identity(checkpoints[name]) for name in ('primary', 'backup_first', 'backup_continued'))
    require(backup == continued and all(a != b for a, b in zip(first, backup, strict=True)),
            'STAGE1_SOLANA_RWX_SOURCE_ROLES')
    return dict(primary=first, backup=backup)


def verify_exporter(entry, root, approved, workload, status, boot, tip, manifest, window, placement, *,
                    source, lock_report_sha, lock_exporter):
    hashes = ('agave_sha256', 'yellowstone_sha256', 'native_config_sha256', 'geyser_config_sha256')
    require(fields(entry, {'runtime', 'image_id', *hashes})
            and all(digest(entry[key]) for key in hashes)
            and entry['agave_sha256'] != entry['yellowstone_sha256']
            and matches(r'[^\s]{0,512}sha256:[0-9a-f]{64}', entry['image_id']),
            'STAGE1_SOLANA_RWX_EXPORTER_APPROVAL')
    runtime_pin = entry['runtime']['sha256']
    runtime = pinned_json(approved_path(root, entry['runtime']), runtime_pin, MAX_POLICY_BYTES)
    require(fields(runtime, {'version', 'scope', 'manifest_sha256', 'observation_unix_ns', 'boot_id',
                             'pid_namespace', 'namespace_pid', 'start_ticks', 'pod_uid', 'container_id',
                             'image_id', 'endpoint_sha256', 'native_config', 'source_role', 'lock_report_sha256',
                             'process_credentials', 'manifest_inode', *hashes})
            and uint(runtime['version'], 2, 2) and runtime['scope'] == EXPORTER_RUNTIME_SCOPE
            and runtime['manifest_sha256'] == manifest and runtime['pod_uid'] == workload['pod_uid']
            and runtime['boot_id'] == boot and all(uint(runtime[key], 1) for key in ('pid_namespace', 'namespace_pid', 'start_ticks'))
            and all(runtime[key] == entry[key] for key in (*hashes, 'image_id'))
            and matches(r'[a-z][a-z0-9-]*://[a-f0-9]{64}', runtime['container_id']), 'STAGE1_SOLANA_RWX_EXPORTER_RUNTIME')
    require(runtime['source_role'] == source and runtime['lock_report_sha256'] == lock_report_sha,
            'STAGE1_SOLANA_RWX_EXPORTER_LOCK_BINDING')
    inode = runtime['manifest_inode']
    require(isinstance(inode, list) and len(inode) == 2 and all(uint(part) for part in inode)
            and inode == lock_exporter['manifest_inode']
            and credentials_match_actor(runtime['process_credentials'], lock_exporter),
            'STAGE1_SOLANA_RWX_EXPORTER_LOCK_ACTOR')
    started, ended = interval(runtime['observation_unix_ns'])
    require(window[0] <= started <= window[1][0] <= window[1][1] <= ended <= window[2],
            'STAGE1_SOLANA_RWX_EXPORTER_WINDOW')
    config = runtime['native_config']
    require(fields(config, {'chain_key', 'source_id', 'manifest_directory', 'shared_reclamation'})
            and config['chain_key'] == CHAIN and config['shared_reclamation'] is True
            and config['manifest_directory'] == approved['manifest_dir']
            and (config['source_id'], runtime['endpoint_sha256']) == tip, 'STAGE1_SOLANA_RWX_EXPORTER_SOURCE')
    require(status['containerID'] == runtime['container_id'] and status['imageID'] == runtime['image_id'],
            'STAGE1_SOLANA_RWX_EXPORTER_CONTAINER')
    require(runtime['container_id'].split('://', 1)[1] not in placement['parser_container_ids'].values(),
            'STAGE1_SOLANA_RWX_EXPORTER_PARSER_ALIAS')
    return {key: runtime[key] for key in ('boot_id', 'pid_namespace', 'namespace_pid', 'start_ticks', 'pod_uid',
                                          'container_id', 'agave_sha256', 'yellowstone_sha256', 'image_id', 'endpoint_sha256')}


def verify_topology(kubernetes, provider, plan, report, placement, window, approved_window,
                    *, approval, root, tips):
    cluster_id = placement['parser_cluster_id']
    require(fields(kubernetes, {'version', 'scope', 'cluster_id', 'observation_unix_ns', 'nodes', 'pods', 'pvcs', 'pvs'})
            and uint(kubernetes['version'], 1, 1) and kubernetes['scope'] == 'SOLANA_BANK_KUBERNETES_INVENTORY'
            and fields(provider, {'version', 'scope', 'cluster_id', 'observation_unix_ns', 'nodes', 'volumes'})
            and uint(provider['version'], 1, 1) and provider['scope'] == 'INDEPENDENT_SOLANA_BANK_RWX_TOPOLOGY'
            and kubernetes['cluster_id'] == provider['cluster_id'] == cluster_id, 'STAGE1_SOLANA_RWX_TOPOLOGY')
    for observation in (kubernetes, provider):
        start, end = interval(observation['observation_unix_ns'])
        require(approved_window[0] <= start <= window[0] <= window[1] <= end <= approved_window[1],
                'STAGE1_SOLANA_RWX_TOPOLOGY_WINDOW')
    nodes = kube_objects(kubernetes, 'nodes', 'Node')
    pods = kube_objects(kubernetes, 'pods', 'Pod', namespaced=True)
    claims = kube_objects(kubernetes, 'pvcs', 'PersistentVolumeClaim', namespaced=True)
    disks = kube_objects(kubernetes, 'pvs', 'PersistentVolume')
    require(fields(provider['volumes'], set(SOURCES)) and isinstance(provider['nodes'], list)
            and 2 <= len(provider['nodes']) <= 6, 'STAGE1_SOLANA_RWX_PROVIDER_ROWS')
    physical = {}
    for node in provider['nodes']:
        require(fields(node, {'provider_id', 'host_id', 'zone_id', 'region', 'zone'})
                and all(identifier(value) for value in node.values()) and node['provider_id'] not in physical,
                'STAGE1_SOLANA_RWX_PROVIDER_NODE')
        physical[node['provider_id']] = node
    parser_nodes, domains = placement['parser_nodes'], placement['parser_domains']
    require(fields(parser_nodes, {'old', 'new'}) and fields(domains, {'old', 'new'}), 'STAGE1_SOLANA_RWX_VERIFIED_PLACEMENT')
    identities = {'parser-a': 'old', 'parser-b': 'new'}
    # Parser A/B name the two stable instances, independently of the old/new writer roles.
    if plan['volumes']['primary']['actors']['parser-a']['boot_id'] == parser_nodes['new']['boot_id']:
        identities = {'parser-a': 'new', 'parser-b': 'old'}
    volume_results = {}
    exporter_results = {}
    helpers = set()
    for source in SOURCES:
        row = provider['volumes'][source]
        require(fields(row, {'namespace', 'claim', 'claim_uid', 'pv_uid', 'csi_driver', 'volume_handle',
                             'storage_id', 'zone_ids', 'actors'}) and fields(row['actors'], set(ROLES))
                and all(identifier(row[key]) for key in ('namespace', 'claim', 'claim_uid', 'pv_uid', 'csi_driver', 'storage_id'))
                and isinstance(row['volume_handle'], str) and 0 < len(row['volume_handle']) <= 512
                and all(character.isprintable() for character in row['volume_handle'])
                and isinstance(row['zone_ids'], list) and 2 <= len(row['zone_ids']) <= 16
                and all(identifier(zone) for zone in row['zone_ids']) and len(set(row['zone_ids'])) == len(row['zone_ids']),
                'STAGE1_SOLANA_RWX_PROVIDER_VOLUME')
        pvc = claims[(row['namespace'], row['claim'])]
        pv = disks[pvc['spec']['volumeName']]
        claim = pv['spec']['claimRef']
        require(row['claim_uid'] == plan['volumes'][source]['volume_id'] == pvc['metadata']['uid'] == claim['uid']
                and row['pv_uid'] == pv['metadata']['uid'] and (claim['namespace'], claim['name']) == (row['namespace'], row['claim'])
                and pvc['status']['phase'] == pv['status']['phase'] == 'Bound'
                and 'ReadWriteMany' in pvc['spec']['accessModes'] and 'ReadWriteMany' in pv['spec']['accessModes']
                and pvc['spec'].get('volumeMode', 'Filesystem') == pv['spec'].get('volumeMode', 'Filesystem') == 'Filesystem'
                and all(row[a] == pv['spec']['csi'][b] for a, b in (('csi_driver', 'driver'), ('volume_handle', 'volumeHandle'))),
                'STAGE1_SOLANA_RWX_CSI_BINDING')
        actor_results = {}
        volume_dirs = set()
        for role in ROLES:
            approved = plan['volumes'][source]['actors'][role]
            observed = report['volumes'][source]['actor_observations'][role]['mount']
            actor = row['actors'][role]
            require(fields(actor, {'namespace', 'pod_name', 'pod_uid', 'container', 'node_name', 'mount_path',
                                   'mount_source', 'mount_root', 'workload'})
                    and actor['node_name'] == approved['node']
                    and all(actor[a] == observed[b] for a, b in (('mount_path', 'point'), ('mount_source', 'source'),
                                                                  ('mount_root', 'root')))
                    and enclosing_path(actor['mount_path'], approved['manifest_dir'], approved['probe_dir'])
                    and observed['fstype'] not in ('virtiofs', '9p', 'overlay', 'tmpfs', 'ramfs', 'rootfs')
                    and identifier(observed['fstype'])
                    and all('rw' in observed[key].split(',') for key in ('options', 'super_options')),
                    'STAGE1_SOLANA_RWX_MOUNT_BINDING')
            exchange_dirs = (approved['manifest_dir'], approved['probe_dir'])
            volume_dirs.add(tuple(PurePosixPath(path).relative_to(actor['mount_path']) for path in exchange_dirs))
            require(len(volume_dirs) == 1, 'STAGE1_SOLANA_RWX_VOLUME_DIRECTORIES')
            node = nodes[actor['node_name']]
            labels, spec = node['metadata']['labels'], node['spec']
            physical_node = physical[spec['providerID']]
            actual = dict(node_name=actor['node_name'], node_uid=node['metadata']['uid'], provider_id=spec['providerID'],
                          boot_id=node['status']['nodeInfo']['bootID'], region=labels['topology.kubernetes.io/region'],
                          zone=labels['topology.kubernetes.io/zone'])
            require(actual['boot_id'] == approved['boot_id'] and actual['zone'] == approved['zone']
                    and all(actual[key] == physical_node[key] for key in ('region', 'zone'))
                    and physical_node['zone_id'] in row['zone_ids'], 'STAGE1_SOLANA_RWX_NODE_BINDING')
            verify_pod_mount(pods[(actor['namespace'], actor['pod_name'])], actor, pvc, actor['mount_path'],
                             approved['uid'], plan['volumes'][source]['gid'], exchange_dirs=exchange_dirs)
            helpers.add(actor['pod_uid'])
            workload = actor['workload']
            require(fields(workload, {'namespace', 'pod_name', 'pod_uid', 'container', 'node_name', 'manifest_dir'})
                    and workload['node_name'] == actor['node_name'] and workload['manifest_dir'] == approved['manifest_dir'],
                    'STAGE1_SOLANA_RWX_WORKLOAD_CONFIG')
            workload_pod = pods[(workload['namespace'], workload['pod_name'])]
            running = verify_pod_mount(workload_pod, workload, pvc, actor['mount_path'],
                                       approved['uid'], plan['volumes'][source]['gid'], exchange_dirs=(approved['manifest_dir'],))
            if role in identities:
                side = identities[role]
                parser = parser_nodes[side]
                require(all(actual[key] == parser[key] for key in NODE_KEYS)
                        and all(workload[key] == parser[key] for key in ('namespace', 'pod_name', 'pod_uid', 'container'))
                        and running['containerID'] == parser['container_id']
                        and all(physical_node[key] == domains[side][key] for key in ('region', 'zone_id', 'host_id')),
                        'STAGE1_SOLANA_RWX_PARSER_FENCE')
            else:
                exporter_results[source] = verify_exporter(
                    approval['exporters'][source], root, approved, workload, running, actual['boot_id'], tips[source],
                    approval['manifest_sha256'], (approved_window[0], window, approved_window[1]), placement,
                    source=source, lock_report_sha=approval['lock_report']['sha256'],
                    lock_exporter=report['volumes'][source]['actor_observations'][role],
                )
            actor_results[role] = dict(**actual, host_id=physical_node['host_id'], zone_id=physical_node['zone_id'],
                                       helper_pod_uid=actor['pod_uid'])
        volume_results[source] = {key: row[key] for key in ('claim_uid', 'pv_uid', 'csi_driver', 'volume_handle', 'storage_id')}
        volume_results[source]['actors'] = actor_results
    first, second = (volume_results[source] for source in SOURCES)
    require(all(first[key] != second[key] for key in ('claim_uid', 'pv_uid', 'storage_id'))
            and (first['csi_driver'], first['volume_handle']) != (second['csi_driver'], second['volume_handle']),
            'STAGE1_SOLANA_RWX_SHARED_CSI_VOLUME')
    first, second = (exporter_results[source] for source in SOURCES)
    excluded_pods = helpers | {parser['pod_uid'] for parser in parser_nodes.values()}
    process_keys = ('boot_id', 'pid_namespace', 'namespace_pid', 'start_ticks')
    require(all(entry['pod_uid'] not in excluded_pods for entry in (first, second))
            and all(first[key] != second[key] for key in ('pod_uid', 'container_id'))
            and tuple(first[key] for key in process_keys) != tuple(second[key] for key in process_keys),
            'STAGE1_SOLANA_RWX_EXPORTER_ALIAS')
    for source in SOURCES:
        volume_results[source]['exporter_runtime'] = exporter_results[source]
    return volume_results


def verify_stage1_solana_rwx(approval_path, approval_sha256, *, manifest_sha256, targets_sha256, field, operational,
                            source_transition=None):
    if approval_path is None:
        require(approval_sha256 is None, 'STAGE1_SOLANA_RWX_MISSING_APPROVAL')
        return dict(scope=SCOPE, verdict='INCONCLUSIVE', reason='STAGE1_SOLANA_RWX_APPROVAL_REQUIRED')
    approval_path = Path(approval_path)
    approval = pinned_json(approval_path, approval_sha256, MAX_POLICY_BYTES)
    require(fields(approval, APPROVAL) and uint(approval['version'], 1, 1) and approval['scope'] == SCOPE
            and digest(manifest_sha256) and approval['manifest_sha256'] == manifest_sha256
            and digest(targets_sha256) and approval['targets_sha256'] == targets_sha256
            and identifier(approval['case']) and identifier(approval['event_id']) and digest(approval['capture_sha256'])
            and digest(approval['source_transition_approval_sha256']) and fields(approval['exporters'], set(SOURCES))
            and uint(approval['clock_uncertainty_ms'], 0, 60_000), 'STAGE1_SOLANA_RWX_CANDIDATE')
    key = approval['case']
    if (key not in field.get('replica_placement', {}).get(CHAIN, [])
            or key not in field.get('observed_zone_outages', [])):
        return dict(scope=SCOPE, verdict='INCONCLUSIVE', reason='STAGE1_SOLANA_RWX_VERIFIED_FIELD_CASE_REQUIRED')
    case = operational['cases'][key]
    require(case['chain_key'] == CHAIN and case['event_id'] == approval['event_id']
            and case['capture_sha256'] == approval['capture_sha256'], 'STAGE1_SOLANA_RWX_FIELD_CASE')
    placement = case['replica_placement']
    require(placement['manifest_sha256'] == manifest_sha256 and placement['verdict'] == 'PASS',
            'STAGE1_SOLANA_RWX_FIELD_PLACEMENT')
    if not isinstance(source_transition, dict) or source_transition.get('verdict') != 'PASS' or (
            source_transition.get('raw_kafka_payloads_verified') is not True):
        return dict(scope=SCOPE, verdict='INCONCLUSIVE', reason='STAGE1_SOLANA_RWX_VERIFIED_SOURCE_REQUIRED')
    tips = exporter_tips(source_transition, approval, case)
    root = approval_path.parent
    plan_pin = approval['rwx_plan']['sha256']
    report = pinned_json(approved_path(root, approval['lock_report']), approval['lock_report']['sha256'], MAX_REPORT)
    require(fields(report, {'version', 'verdict', 'scope', 'plan_sha256', 'independently_attested_topology',
                            'volumes', 'observation'}) and uint(report['version'], 1, 1)
            and report['verdict'] == 'PASS' and report['scope'] == 'site' and report['plan_sha256'] == plan_pin
            and report['independently_attested_topology'] is False, 'STAGE1_SOLANA_RWX_LOCK_REPORT')
    clock, wall = verify_observation(report, approval, case)
    plan = replay_locks(approved_path(root, approval['rwx_plan']), plan_pin, report, clock)
    kubernetes, provider = (pinned_json(approved_path(root, approval[key]), approval[key]['sha256'], MAX_REPORT)
                            for key in ('kubernetes', 'provider'))
    volumes = verify_topology(kubernetes, provider, plan, report, placement, wall, approval['preflight_window_unix_ns'],
                              approval=approval, root=root, tips=tips)
    return dict(scope=SCOPE, verdict='PASS', manifest_sha256=manifest_sha256, targets_sha256=targets_sha256,
                approval_sha256=approval_sha256, case=key, event_id=approval['event_id'],
                capture_sha256=approval['capture_sha256'], lock_report_sha256=approval['lock_report']['sha256'],
                independently_attested_topology=True, volumes=volumes)

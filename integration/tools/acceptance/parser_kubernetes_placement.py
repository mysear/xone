#!/usr/bin/env python3
"""Observe selected Kubernetes Parser placement and bound CSI volumes through read-only GETs."""

import argparse
import calendar
from datetime import datetime
import ipaddress
import json
import os
from pathlib import PurePosixPath
import re
import selectors
import subprocess
import sys
import time
from urllib.parse import quote, urlencode

from parser_build_manifest import require, unique_object


SCOPE = 'KUBERNETES_PARSER_PLACEMENT'
ROUTER_SCOPE = 'KUBERNETES_ROUTER_PLACEMENT'
ROUTER_ROLES = {'first', 'second'}
CAPTURE_SECONDS = 60
MAX_RESPONSE_BYTES = 4 << 20
MAX_CAPTURE_BYTES = 32 << 20
ATTACHMENT_PATH = '/apis/storage.k8s.io/v1/volumeattachments'
READ_WRITE_MODES = {'ReadWriteOnce', 'ReadWriteMany', 'ReadWriteOncePod'}


def object_member(value, key, default=None):
    require(isinstance(value, dict), 'PARSER_PLACEMENT_OBJECT')
    member = value.get(key, default)
    require(isinstance(member, dict), 'PARSER_PLACEMENT_OBJECT')
    return member


def list_member(value, key):
    members = value.get(key, [])
    require(isinstance(members, list) and all(isinstance(member, dict) for member in members), 'PARSER_PLACEMENT_LIST')
    return members


def identifier(value):
    require(isinstance(value, str) and 0 < len(value) <= 2048 and value.isprintable()
            and value == value.strip(), 'PARSER_PLACEMENT_IDENTIFIER')
    return value


def metadata(resource):
    meta = object_member(resource, 'metadata')
    require(meta.get('deletionTimestamp') is None, 'PARSER_PLACEMENT_DELETING')
    identifier(meta.get('name'))
    identifier(meta.get('uid'))
    return meta


def exactly_one(items, message):
    require(len(items) == 1, message)
    return items[0]


def mount_parts(value):
    require(isinstance(value, str) and 0 < len(value) <= 4096 and value.isprintable()
            and value.startswith('/') and not value.startswith('//'), 'PARSER_PLACEMENT_MOUNT_PATH')
    path = PurePosixPath(value)
    require(str(path) == value and '..' not in path.parts, 'PARSER_PLACEMENT_MOUNT_PATH')
    return path.parts


def state_claim(pod, container, mount_path):
    spec = object_member(pod, 'spec')
    require(spec.get('hostNetwork', False) is False and spec.get('hostPID', False) is False,
            'PARSER_PLACEMENT_HOST_NAMESPACE')
    containers = list_member(spec, 'containers')
    for entry in containers + list_member(spec, 'initContainers') + list_member(spec, 'ephemeralContainers'):
        security = object_member(entry, 'securityContext', {})
        capabilities = object_member(security, 'capabilities', {}).get('add', [])
        require(security.get('privileged', False) is False and isinstance(capabilities, list)
                and all(isinstance(cap, str) and cap.upper().removeprefix('CAP_') not in ('SYS_ADMIN', 'ALL')
                        for cap in capabilities), 'PARSER_PLACEMENT_PRIVILEGED_CONTAINER')
    selected = exactly_one([entry for entry in containers if entry.get('name') == container], 'PARSER_PLACEMENT_CONTAINER')
    mounts = list_member(selected, 'volumeMounts')
    state_mount = exactly_one([entry for entry in mounts if entry.get('mountPath') == mount_path],
                              'PARSER_PLACEMENT_STATE_MOUNT')
    parts = mount_parts(mount_path)
    require(len(parts) > 1 and state_mount.get('readOnly', False) is False
            and state_mount.get('subPath', '') == '' and state_mount.get('subPathExpr', '') == ''
            and state_mount.get('mountPropagation', 'None') == 'None', 'PARSER_PLACEMENT_STATE_MOUNT')
    other_paths = [entry.get('mountPath') for entry in mounts if entry is not state_mount]
    other_paths.extend(entry.get('devicePath') for entry in list_member(selected, 'volumeDevices'))
    for other in other_paths:
        sibling = mount_parts(other)
        shared = min(len(parts), len(sibling))
        require(parts[:shared] != sibling[:shared], 'PARSER_PLACEMENT_OVERLAPPING_MOUNT')
    volume_name = identifier(state_mount.get('name'))
    volume = exactly_one([entry for entry in list_member(spec, 'volumes') if entry.get('name') == volume_name],
                         'PARSER_PLACEMENT_STATE_VOLUME')
    require(set(volume) == {'name', 'persistentVolumeClaim'}, 'PARSER_PLACEMENT_STATE_VOLUME')
    claim = object_member(volume, 'persistentVolumeClaim')
    require(claim.get('readOnly', False) is False, 'PARSER_PLACEMENT_STATE_VOLUME')
    return identifier(claim.get('claimName'))


def started_unix_ns(value):
    require(isinstance(value, str), 'PARSER_PLACEMENT_CONTAINER_STARTED')
    parts = re.fullmatch(r'(\d{4}-\d{2}-\d{2}T\d\d:\d\d:\d\d)(?:\.(\d{1,9}))?(Z|[+-]\d\d:\d\d)', value)
    require(parts is not None, 'PARSER_PLACEMENT_CONTAINER_STARTED')
    seconds, fraction, offset = parts.groups()
    try:
        date = datetime.fromisoformat(seconds + ('+00:00' if offset == 'Z' else offset))
    except ValueError as error:
        raise ValueError('PARSER_PLACEMENT_CONTAINER_STARTED') from error
    result = calendar.timegm(date.utctimetuple()) * 10**9 + int((fraction or '').ljust(9, '0'))
    require(result > 0, 'PARSER_PLACEMENT_CONTAINER_STARTED')
    return result


def running_container(pod, container, mount_path=None):
    status = object_member(pod, 'status')
    require(status.get('phase') == 'Running', 'PARSER_PLACEMENT_POD_NOT_RUNNING')
    selected = exactly_one([entry for entry in list_member(status, 'containerStatuses') if entry.get('name') == container],
                           'PARSER_PLACEMENT_CONTAINER_STATUS')
    if mount_path is not None:
        require(all(entry.get('readOnly', False) is False for entry in list_member(selected, 'volumeMounts')
                    if entry.get('mountPath') == mount_path), 'PARSER_PLACEMENT_STATE_MOUNT')
    state = object_member(selected, 'state')
    require(set(state) == {'running'}, 'PARSER_PLACEMENT_CONTAINER_NOT_RUNNING')
    running = object_member(state, 'running')
    container_id = identifier(selected.get('containerID'))
    require(re.fullmatch(r'[a-z][a-z0-9-]*://[a-f0-9]{64}', container_id) is not None, 'PARSER_PLACEMENT_CONTAINER_ID')
    restart_count = selected.get('restartCount')
    require(type(restart_count) is int and 0 <= restart_count <= 2**31 - 1, 'PARSER_PLACEMENT_RESTART_COUNT')
    try:
        pod_ip = ipaddress.ip_address(identifier(status.get('podIP')))
    except ValueError as error:
        raise ValueError('PARSER_PLACEMENT_POD_IP') from error
    require(not (pod_ip.is_unspecified or pod_ip.is_multicast or pod_ip.is_loopback)
            and getattr(pod_ip, 'scope_id', None) is None, 'PARSER_PLACEMENT_POD_IP')
    return str(pod_ip), container_id, restart_count, started_unix_ns(running.get('startedAt'))


def rw_modes(spec):
    modes = spec.get('accessModes')
    require(isinstance(modes, list) and all(isinstance(mode, str) for mode in modes), 'PARSER_PLACEMENT_ACCESS_MODES')
    return set(modes) & READ_WRITE_MODES


def attached_volume(attachments, pv_name, node_name, driver):
    selected = []
    for resource in attachments:
        spec = object_member(resource, 'spec')
        source = object_member(spec, 'source')
        if source.get('persistentVolumeName') != pv_name:
            continue
        if spec.get('nodeName') != node_name:
            require(object_member(resource, 'status', {}).get('attached') is not True, 'PARSER_PLACEMENT_CSI_ATTACHMENT')
            continue
        require(source.get('inlineVolumeSpec') is None and spec.get('attacher') == driver,
                'PARSER_PLACEMENT_CSI_ATTACHMENT')
        selected.append(resource)
    attachment = exactly_one(selected, 'PARSER_PLACEMENT_CSI_ATTACHMENT')
    require(object_member(attachment, 'status').get('attached') is True, 'PARSER_PLACEMENT_CSI_ATTACHMENT')
    return metadata(attachment)


def project_workload(pod, node, container, mount_path=None):
    pod_meta, node_meta = map(metadata, (pod, node))
    namespace = identifier(pod_meta.get('namespace'))
    node_name = node_meta['name']
    require(object_member(pod, 'spec').get('nodeName') == node_name, 'PARSER_PLACEMENT_NODE')
    pod_ip, container_id, restart_count, started = running_container(pod, container, mount_path)
    labels = object_member(node_meta, 'labels')
    node_spec = object_member(node, 'spec')
    node_info = object_member(object_member(node, 'status'), 'nodeInfo')
    return dict(namespace=namespace, pod_name=pod_meta['name'], pod_uid=pod_meta['uid'], pod_ip=pod_ip,
                container=container, container_id=container_id, container_restart_count=restart_count,
                container_started_unix_ns=started, node_name=node_name, node_uid=node_meta['uid'],
                provider_id=identifier(node_spec.get('providerID')), boot_id=identifier(node_info.get('bootID')),
                region=identifier(labels.get('topology.kubernetes.io/region')),
                zone=identifier(labels.get('topology.kubernetes.io/zone')))


def project_instance(pod, node, pvc, pv, attachments, container, mount_path):
    """Project one exact approved Pod, Node and read-write CSI state directory."""
    workload = project_workload(pod, node, container, mount_path)
    claim_meta, pv_meta = map(metadata, (pvc, pv))
    namespace, node_name = workload['namespace'], workload['node_name']
    claim_name = state_claim(pod, container, mount_path)
    require(claim_meta.get('namespace') == namespace and claim_meta['name'] == claim_name,
            'PARSER_PLACEMENT_CLAIM')
    claim_spec, pv_spec = object_member(pvc, 'spec'), object_member(pv, 'spec')
    require(object_member(pvc, 'status').get('phase') == 'Bound' and object_member(pv, 'status').get('phase') == 'Bound'
            and claim_spec.get('volumeName') == pv_meta['name'], 'PARSER_PLACEMENT_BOUND_VOLUME')
    claim_ref = object_member(pv_spec, 'claimRef')
    require((claim_ref.get('namespace'), claim_ref.get('name'), claim_ref.get('uid'))
            == (namespace, claim_name, claim_meta['uid']), 'PARSER_PLACEMENT_CLAIM_BINDING')
    require(claim_spec.get('volumeMode', 'Filesystem') == pv_spec.get('volumeMode', 'Filesystem') == 'Filesystem'
            and rw_modes(claim_spec) & rw_modes(pv_spec), 'PARSER_PLACEMENT_VOLUME_MODE')
    mount_options = pv_spec.get('mountOptions', [])
    require(isinstance(mount_options, list) and all(isinstance(options, str)
            and 'ro' not in (option.strip() for option in options.split(',')) for options in mount_options),
            'PARSER_PLACEMENT_VOLUME_MODE')
    csi = object_member(pv_spec, 'csi')
    require(csi.get('readOnly', False) is False, 'PARSER_PLACEMENT_VOLUME_MODE')
    driver = identifier(csi.get('driver'))
    attachment = attached_volume(attachments, pv_meta['name'], node_name, driver)
    return dict(workload, mount_path=mount_path,
                claim_name=claim_name, claim_uid=claim_meta['uid'], pv_name=pv_meta['name'], pv_uid=pv_meta['uid'],
                csi_driver=driver, volume_handle=identifier(csi.get('volumeHandle')), attachment_uid=attachment['uid'])


class KubernetesReader:
    def __init__(self, context, deadline):
        self.context = identifier(context)
        self.deadline = deadline
        self.remaining_bytes = MAX_CAPTURE_BYTES

    def remaining(self):
        seconds = self.deadline - time.monotonic()
        require(seconds > 0, 'PARSER_PLACEMENT_TIMEOUT')
        return seconds

    def get(self, path, kind):
        limit = min(MAX_RESPONSE_BYTES, self.remaining_bytes)
        require(limit > 0, 'PARSER_PLACEMENT_RESPONSE_LIMIT')
        command = ['kubectl', '--context', self.context, '--request-timeout', f'{self.remaining():.3f}s', 'get', '--raw', path]
        try:
            child = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        except OSError as error:
            raise ValueError('PARSER_PLACEMENT_KUBECTL') from error
        try:
            raw = bytearray()
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                while True:
                    require(selector.select(self.remaining()), 'PARSER_PLACEMENT_TIMEOUT')
                    chunk = os.read(child.stdout.fileno(), min(65536, limit - len(raw) + 1))
                    if not chunk:
                        break
                    raw.extend(chunk)
                    require(len(raw) <= limit, 'PARSER_PLACEMENT_RESPONSE_LIMIT')
            require(child.wait(timeout=self.remaining()) == 0, 'PARSER_PLACEMENT_KUBECTL')
        except subprocess.TimeoutExpired as error:
            raise ValueError('PARSER_PLACEMENT_TIMEOUT') from error
        finally:
            child.stdout.close()
            if child.poll() is None:
                child.kill()
                try:
                    child.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    pass
        self.remaining_bytes -= len(raw)
        resource = json.loads(raw, object_pairs_hook=unique_object)
        require(isinstance(resource, dict) and resource.get('kind') == kind, 'PARSER_PLACEMENT_RESOURCE_KIND')
        return resource

    def attachments(self, pv_names):
        matches, seen_tokens = [], set()
        token, version = '', None
        while True:
            params = {'limit': 128}
            if token:
                params['continue'] = token
            page = self.get(f'{ATTACHMENT_PATH}?{urlencode(params)}', 'VolumeAttachmentList')
            meta = object_member(page, 'metadata')
            page_version = identifier(meta.get('resourceVersion'))
            require(version in (None, page_version), 'PARSER_PLACEMENT_ATTACHMENT_SNAPSHOT_CHANGED')
            version = page_version
            for item in list_member(page, 'items'):
                source = object_member(object_member(item, 'spec'), 'source')
                if source.get('persistentVolumeName') in pv_names:
                    matches.append(item)
            token = meta.get('continue', '')
            if token == '':
                return matches
            require(isinstance(token, str) and 0 < len(token) <= 8192 and token not in seen_tokens,
                    'PARSER_PLACEMENT_ATTACHMENT_CURSOR')
            seen_tokens.add(token)


def resource_name(value):
    require(isinstance(value, str) and re.fullmatch(r'[a-z0-9](?:[a-z0-9.-]{0,251}[a-z0-9])?', value) is not None,
            'PARSER_PLACEMENT_RESOURCE_NAME')
    return quote(value, safe='')


def read_instances(reader, instances):
    resources = {}
    for role, namespace, pod_name, container, mount_path in instances:
        scope = f'/api/v1/namespaces/{resource_name(namespace)}'
        pod = reader.get(f'{scope}/pods/{resource_name(pod_name)}', 'Pod')
        pod_meta = metadata(pod)
        require((pod_meta['name'], pod_meta.get('namespace')) == (pod_name, namespace), 'PARSER_PLACEMENT_POD')
        claim_name = state_claim(pod, container, mount_path)
        node_name = object_member(pod, 'spec').get('nodeName')
        node = reader.get(f'/api/v1/nodes/{resource_name(node_name)}', 'Node')
        pvc = reader.get(f'{scope}/persistentvolumeclaims/{resource_name(claim_name)}', 'PersistentVolumeClaim')
        pv_name = object_member(pvc, 'spec').get('volumeName')
        pv = reader.get(f'/api/v1/persistentvolumes/{resource_name(pv_name)}', 'PersistentVolume')
        resources[role] = (pod, node, pvc, pv, container, mount_path)
    attachments = reader.attachments({metadata(entry[3])['name'] for entry in resources.values()})
    observed, versions = {}, {}
    for role, (pod, node, pvc, pv, container, mount_path) in resources.items():
        row = project_instance(pod, node, pvc, pv, attachments, container, mount_path)
        selected_attachment = exactly_one([item for item in attachments if object_member(item, 'metadata').get('uid')
                                           == row['attachment_uid']], 'PARSER_PLACEMENT_CSI_ATTACHMENT')
        observed[role] = row
        versions[role] = tuple(identifier(metadata(item).get('resourceVersion'))
                               for item in (pod, node, pvc, pv, selected_attachment))
    return observed, versions


def capture_placement(context, cluster_id, instances):
    roles = {entry[0] for entry in instances}
    require(roles in ({'old', 'new'}, {'new'}) and len(roles) == len(instances), 'PARSER_PLACEMENT_ROLES')
    cluster_id = identifier(cluster_id)
    reader = KubernetesReader(context, time.monotonic() + CAPTURE_SECONDS)
    started = time.time_ns()
    before, versions = read_instances(reader, instances)
    after, after_versions = read_instances(reader, instances)
    finished = time.time_ns()
    reader.remaining()
    require(before == after and versions == after_versions, 'PARSER_PLACEMENT_CHANGED')
    require(0 < started <= finished, 'PARSER_PLACEMENT_CLOCK')
    return dict(version=1, scope=SCOPE, cluster_id=cluster_id, observation_unix_ns=[started, finished], instances=after)


def read_router_instances(reader, instances):
    observed, versions = {}, {}
    for role, namespace, pod_name, container in instances:
        scope = f'/api/v1/namespaces/{resource_name(namespace)}'
        pod = reader.get(f'{scope}/pods/{resource_name(pod_name)}', 'Pod')
        pod_meta = metadata(pod)
        require((pod_meta['name'], pod_meta.get('namespace')) == (pod_name, namespace), 'PARSER_PLACEMENT_POD')
        node_name = object_member(pod, 'spec').get('nodeName')
        node = reader.get(f'/api/v1/nodes/{resource_name(node_name)}', 'Node')
        observed[role] = project_workload(pod, node, container)
        versions[role] = tuple(identifier(metadata(item).get('resourceVersion')) for item in (pod, node))
    return observed, versions


def capture_router_placement(context, cluster_id, instances):
    require({entry[0] for entry in instances} == ROUTER_ROLES and len(instances) == len(ROUTER_ROLES),
            'ROUTER_PLACEMENT_ROLES')
    cluster_id = identifier(cluster_id)
    reader = KubernetesReader(context, time.monotonic() + CAPTURE_SECONDS)
    started = time.time_ns()
    before, versions = read_router_instances(reader, instances)
    after, after_versions = read_router_instances(reader, instances)
    finished = time.time_ns()
    reader.remaining()
    require(before == after and versions == after_versions, 'PARSER_PLACEMENT_CHANGED')
    require(0 < started <= finished, 'PARSER_PLACEMENT_CLOCK')
    return dict(version=1, scope=ROUTER_SCOPE, cluster_id=cluster_id, observation_unix_ns=[started, finished], instances=after)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--context', required=True)
    parser.add_argument('--cluster-id', required=True)
    workload = parser.add_mutually_exclusive_group(required=True)
    workload.add_argument('--instance', action='append', nargs=5,
                          metavar=('ROLE', 'NAMESPACE', 'POD', 'CONTAINER', 'MOUNT_PATH'))
    workload.add_argument('--router-instance', action='append', nargs=4,
                          metavar=('ROLE', 'NAMESPACE', 'POD', 'CONTAINER'))
    args = parser.parse_args()
    try:
        if args.router_instance is not None:
            receipt = capture_router_placement(args.context, args.cluster_id, args.router_instance)
        else:
            receipt = capture_placement(args.context, args.cluster_id, args.instance)
    except (OSError, UnicodeError, RecursionError):
        print('PARSER_PLACEMENT_UNAVAILABLE', file=sys.stderr)
        return 1
    except ValueError as error:
        print(str(error), file=sys.stderr)
        return 1
    print(json.dumps(receipt, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    sys.exit(main())

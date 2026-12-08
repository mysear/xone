#!/usr/bin/env python3
"""Render the Stage 1 single-chain Kubernetes workloads as a JSON List."""

import argparse
import json
from pathlib import Path
import re


DEFAULT_TARGETS = Path(__file__).resolve().parents[2] / "integration/config/chain-targets.json"
MAX_INPUT_BYTES = 1 << 20
GO_PARSER = "chain-parser-go"
RUST_PARSER = "chain-parser-rust"
ROUTER = "dex-router"
CHAIN_IDS = {
    "ethereum": 1,
    "base": 8453,
    "bsc": 56,
    "solana": None,
    "arbitrum": 42161,
    "optimism": 10,
    "polygon": 137,
    "avalanche": 43114,
}
PORTS = {
    GO_PARSER: {"api": 8091, "state-control": 8191},
    RUST_PARSER: {"api": 8092, "state-control": 8192},
    ROUTER: {"api": 8080},
}
RESOURCE_NAMES = ("cpu", "memory", "ephemeral-storage")
STATE_PATH = "/var/lib/xone"
SECRET_PATH = "/run/secrets"
RUNTIME_CONFIG_PATH = "/run/xone-config"
BANK_EXCHANGES = ("primary", "backup")
DNS_LABEL = re.compile(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?")
IMAGE = re.compile(
    r"(?:[a-z0-9](?:[a-z0-9.-]*[a-z0-9])?:[0-9]{1,5}/)?"
    r"[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*"
    r"(?:/[a-z0-9]+(?:(?:[._]|__|-+)[a-z0-9]+)*)*"
    r"@sha256:[0-9a-f]{64}"
)
CPU = re.compile(r"([1-9][0-9]{0,17})(m?)")
BYTES = re.compile(r"([1-9][0-9]{0,17})(Ki|Mi|Gi|Ti)?")


def unique_keys(items):
    result = {}
    for key, value in items:
        if key in result:
            raise ValueError("duplicate JSON field")
        result[key] = value
    return result


def load_json(path):
    with path.open("rb") as file:
        data = file.read(MAX_INPUT_BYTES + 1)
    if len(data) > MAX_INPUT_BYTES:
        raise ValueError("JSON exceeds 1 MiB")
    return json.loads(data.decode("utf-8"), object_pairs_hook=unique_keys)


def exact_fields(value, fields, name):
    if not isinstance(value, dict) or set(value) != set(fields):
        raise ValueError(f"invalid fields in {name}")
    return value


def dns_name(value, name, *, single_label=False):
    if not isinstance(value, str) or not value or len(value) > 253:
        raise ValueError(f"invalid DNS name for {name}")
    labels = [value] if single_label else value.split(".")
    if any(DNS_LABEL.fullmatch(label) is None for label in labels):
        raise ValueError(f"invalid DNS name for {name}")


def quantity(value, cpu, name):
    pattern = CPU if cpu else BYTES
    match = pattern.fullmatch(value) if isinstance(value, str) else None
    if match is None:
        raise ValueError(f"invalid positive resource quantity for {name}")
    amount, suffix = match.groups()
    scale = (
        {"m": 1, "": 1000} if cpu
        else {None: 1, "Ki": 1 << 10, "Mi": 1 << 20, "Gi": 1 << 30, "Ti": 1 << 40}
    )
    result = int(amount) * scale[suffix]
    if result > (1 << 63) - 1:
        raise ValueError(f"resource quantity exceeds supported range for {name}")
    return result


def validate_targets(targets):
    if (not isinstance(targets, dict) or type(targets.get("schema_version")) is not int
            or targets["schema_version"] != 1):
        raise ValueError("invalid chain targets schema version")
    entries = exact_fields(targets.get("targets"), CHAIN_IDS, "chain targets")
    identities = {}
    for chain, chain_id in CHAIN_IDS.items():
        if chain_id is None:
            owner, family, key = RUST_PARSER, "solana", "solana:mainnet-beta"
        else:
            owner, family, key = GO_PARSER, "evm", f"evm:{chain_id}"
        entry = entries[chain]
        if (not isinstance(entry, dict) or entry.get("owner") != owner or entry.get("family") != family
                or entry.get("chain_key") != key or type(entry.get("chain_id")) is not type(chain_id)
                or entry.get("chain_id") != chain_id):
            raise ValueError(f"unexpected chain identity or owner for {chain}")
        genesis = entry.get("genesis_hash")
        fingerprint = r"[1-9A-HJ-NP-Za-km-z]{32,44}" if chain_id is None else r"0x[0-9a-f]{64}"
        if not isinstance(genesis, str) or re.fullmatch(fingerprint, genesis) is None:
            raise ValueError(f"invalid genesis fingerprint for {chain}")
        identities[chain] = {"KEY": key, "OWNER": owner, "GENESIS": genesis}
    return identities


def validate_plan(plan):
    exact_fields(plan, ("version", "namespace", "cluster_domain", "zones", "storage_class",
                       "parser_storage", "images", "resources", "chains"), "deployment plan")
    if type(plan["version"]) is not int or plan["version"] != 1:
        raise ValueError("invalid deployment plan version")
    dns_name(plan["namespace"], "namespace", single_label=True)
    dns_name(plan["cluster_domain"], "cluster_domain")
    dns_name(plan["storage_class"], "storage_class")
    zones = plan["zones"]
    if not isinstance(zones, list) or len(zones) != 2 or zones[0] == zones[1]:
        raise ValueError("two distinct zones are required")
    for zone in zones:
        dns_name(zone, "zone", single_label=True)
    quantity(plan["parser_storage"], False, "parser_storage")

    images = exact_fields(plan["images"], PORTS, "images")
    resources = exact_fields(plan["resources"], PORTS, "resources")
    for binary in PORTS:
        image = images[binary]
        if not isinstance(image, str) or len(image) > 384 or IMAGE.fullmatch(image) is None:
            raise ValueError(f"image for {binary} requires a SHA-256 digest")
        sizes = exact_fields(resources[binary], ("requests", "limits"), f"{binary} resources")
        requests = exact_fields(sizes["requests"], RESOURCE_NAMES, f"{binary} resource requests")
        limits = exact_fields(sizes["limits"], RESOURCE_NAMES, f"{binary} resource limits")
        for resource in RESOURCE_NAMES:
            name = f"{binary} {resource}"
            requested = quantity(requests[resource], resource == "cpu", name)
            limit = quantity(limits[resource], resource == "cpu", name)
            if requested > limit:
                raise ValueError(f"request exceeds limit for {name}")

    chains = exact_fields(plan["chains"], CHAIN_IDS, "chains")
    names = set()
    for chain, assignment in chains.items():
        roles = ("parser", "router")
        fields = (*roles, "bank_exchange") if chain == "solana" else roles
        exact_fields(assignment, fields, f"{chain} workload inputs")
        for role in roles:
            secrets = assignment[role]
            if not isinstance(secrets, list) or len(secrets) != 2:
                raise ValueError(f"two Secret names are required for {chain} {role}")
            for name in secrets:
                dns_name(name, f"{chain} {role} Secret")
                if name in names:
                    raise ValueError("every workload requires a distinct Secret name")
                names.add(name)
        if chain == "solana":
            exchanges = exact_fields(assignment["bank_exchange"], BANK_EXCHANGES, "Solana Bank exchange PVCs")
            owner_claims = {f"state-xone-{slug}-parser-{replica}-0" for slug in CHAIN_IDS for replica in ("a", "b")}
            for claim in exchanges.values():
                dns_name(claim, "Solana Bank exchange PVC")
                if claim in owner_claims:
                    raise ValueError("a Parser state claim cannot be a Bank exchange PVC")
            if len(set(exchanges.values())) != len(BANK_EXCHANGES):
                raise ValueError("Solana Bank exchange PVCs must be distinct")


def object_meta(name, namespace, labels):
    return {"name": name, "namespace": namespace, "labels": labels}


def service(name, namespace, selector, ports, *, headless):
    spec = {
        "type": "ClusterIP",
        "selector": selector,
        "ports": [{"name": label, "port": port, "targetPort": label} for label, port in ports.items()],
    }
    if headless:
        spec.update(clusterIP="None", publishNotReadyAddresses=True)
    return {"apiVersion": "v1", "kind": "Service", "metadata": object_meta(name, namespace, selector), "spec": spec}


def probes(binary, pod_dns):
    def probe(path, period, failures):
        result = {"timeoutSeconds": 5, "periodSeconds": period, "failureThreshold": failures}
        if binary == ROUTER:
            result["httpGet"] = {"path": path, "port": "api", "scheme": "HTTP"}
        else:
            port = PORTS[binary]["api"]
            result["exec"] = {"command": [
                "/bin/sh", "-ec", 'code=$("$@"); [ "$code" = 200 ]', "xone-health",
                "/usr/bin/curl", "-q", "--noproxy", "*", "--proto", "=https",
                "--silent", "--show-error", "--fail", "--connect-timeout", "2", "--max-time", "4",
                "--cacert", f"{SECRET_PATH}/health-ca.pem", "--cert", f"{SECRET_PATH}/health-client.pem",
                "--key", f"{SECRET_PATH}/health-client.key", "--resolve", f"{pod_dns}:{port}:127.0.0.1",
                "--output", "/dev/null", "--write-out", "%{http_code}", f"https://{pod_dns}:{port}{path}",
            ]}
        return result

    return {
        "startupProbe": probe("/health/live", 5, 120),
        "livenessProbe": probe("/health/live", 10, 3),
        "readinessProbe": probe("/health/ready", 5, 1),
    }


def stateful_set(plan, chain, prefix, labels, binary, replica, zone, secret, chain_identity):
    name = f"{prefix}-{replica}"
    headless = f"{prefix}-nodes"
    namespace = plan["namespace"]
    pod_dns = f"{name}-0.{headless}.{namespace}.svc.{plan['cluster_domain']}"
    dns_name(pod_dns, "StatefulSet Pod FQDN")
    labels = {**labels, "xone.io/replica": replica}
    resources = plan["resources"][binary]
    mounts = [
        {"name": "state", "mountPath": STATE_PATH},
        {"name": "instance-config", "mountPath": SECRET_PATH, "readOnly": True},
        {"name": "runtime-config", "mountPath": RUNTIME_CONFIG_PATH},
    ]
    volumes = [
        {"name": "instance-config", "secret": {"secretName": secret, "defaultMode": 0o440}},
        {"name": "runtime-config", "emptyDir": {"medium": "Memory", "sizeLimit": "16Mi"}},
    ]
    if binary == RUST_PARSER:
        exchanges = plan["chains"][chain]["bank_exchange"]
        for source in BANK_EXCHANGES:
            exchange = f"bank-{source}"
            mounts.append({"name": exchange, "mountPath": f"/run/xone-bank/{source}"})
            volumes.append({"name": exchange, "persistentVolumeClaim": {"claimName": exchanges[source]}})

    identity = {
        "XONE_POD_NAME": "metadata.name", "XONE_POD_UID": "metadata.uid", "XONE_POD_IP": "status.podIP",
    }
    container = {
        "name": binary,
        "image": plan["images"][binary],
        "command": ["/usr/local/bin/xone-kubernetes-start"],
        "args": [binary],
        "env": [
            *({"name": f"XONE_EXPECTED_CHAIN_{key}", "value": value} for key, value in chain_identity.items()),
            *({"name": key, "valueFrom": {"fieldRef": {"fieldPath": field}}} for key, field in identity.items()),
        ],
        "ports": [{"name": port_name, "containerPort": port} for port_name, port in PORTS[binary].items()],
        "resources": resources,
        "securityContext": {"allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}},
        "volumeMounts": mounts,
        **probes(binary, pod_dns),
    }
    pod = {
        "automountServiceAccountToken": False,
        "nodeSelector": {"topology.kubernetes.io/zone": zone, "kubernetes.io/os": "linux"},
        "securityContext": {
            "runAsNonRoot": True,
            "runAsUser": 65532,
            "runAsGroup": 65532,
            "fsGroup": 65532,
            "fsGroupChangePolicy": "OnRootMismatch",
            "seccompProfile": {"type": "RuntimeDefault"},
        },
        "terminationGracePeriodSeconds": 60,
        "containers": [container],
        "volumes": volumes,
    }
    spec = {
        "replicas": 1,
        "serviceName": headless,
        "podManagementPolicy": "Parallel",
        "updateStrategy": {"type": "OnDelete"},
        "selector": {"matchLabels": labels},
        "template": {"metadata": {"labels": labels}, "spec": pod},
    }
    if binary == ROUTER:
        pod["volumes"].append({"name": "state", "emptyDir": {"sizeLimit": resources["limits"]["ephemeral-storage"]}})
    else:
        spec["volumeClaimTemplates"] = [{
            "metadata": {"name": "state"},
            "spec": {
                "accessModes": ["ReadWriteOnce"],
                "storageClassName": plan["storage_class"],
                "resources": {"requests": {"storage": plan["parser_storage"]}},
            },
        }]
    return {"apiVersion": "apps/v1", "kind": "StatefulSet", "metadata": object_meta(name, namespace, labels), "spec": spec}


def render(plan, targets):
    identities = validate_targets(targets)
    validate_plan(plan)
    namespace = plan["namespace"]
    items = []
    for chain, identity in identities.items():
        for role, binary in (("parser", identity["OWNER"]), ("router", ROUTER)):
            prefix = f"xone-{chain}-{role}"
            labels = {"app.kubernetes.io/part-of": "xone", "xone.io/chain": chain, "xone.io/role": role}
            items.extend([
                service(prefix, namespace, labels, PORTS[binary], headless=False),
                service(f"{prefix}-nodes", namespace, labels, PORTS[binary], headless=True),
                {
                    "apiVersion": "policy/v1",
                    "kind": "PodDisruptionBudget",
                    "metadata": object_meta(prefix, namespace, labels),
                    "spec": {
                        "selector": {"matchLabels": labels}, "minAvailable": 1,
                        "unhealthyPodEvictionPolicy": "AlwaysAllow",
                    },
                },
            ])
            for replica, zone, secret in zip(("a", "b"), plan["zones"], plan["chains"][chain][role]):
                items.append(stateful_set(plan, chain, prefix, labels, binary, replica, zone, secret, identity))
    return {"apiVersion": "v1", "kind": "List", "items": items}


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument("--plan", type=Path, required=True)
    cli.add_argument("--targets", type=Path, default=DEFAULT_TARGETS)
    args = cli.parse_args()
    try:
        manifest = render(load_json(args.plan), load_json(args.targets))
    except OSError:
        cli.error("cannot read deployment plan or chain targets")
    except (UnicodeError, json.JSONDecodeError):
        cli.error("deployment plan and chain targets must be valid UTF-8 JSON")
    except (ValueError, RecursionError) as error:
        cli.error(str(error))
    print(json.dumps(manifest, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()

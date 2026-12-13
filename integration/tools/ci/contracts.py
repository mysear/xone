#!/usr/bin/env python3
"""Check protocol, golden data and vendored source copies across services."""
from pathlib import Path
import hashlib
import json
import os
import re

from prepare_router_evm import router_evm_files

root = Path(__file__).resolve().parents[3]
services = ['chain-parser-go', 'chain-parser-rust', 'dex-router']
checked = []


def check_copy(source, target):
    if not source.is_file():
        raise SystemExit(f'Missing source fixture: {source.relative_to(root)}')
    if not target.is_file():
        raise SystemExit(f'Contract mismatch: {target.relative_to(root)}')
    data = source.read_bytes()
    if data != target.read_bytes():
        raise SystemExit(f'Contract mismatch: {target.relative_to(root)}')
    checked.append(str(target.relative_to(root)))
    return data


# ManagedPool original-run archives are evidence for the Router's projected vectors.
go_archives = {
    'managed-v2-bpt-exact-out.json.gz',
    'managed-v2-scheduled-breaker-exact-out.json.gz',
}
contract_path = re.compile(r'test/contracts/([a-zA-Z0-9_.-]+\.json(?:\.gz)?)(?=["\x60])')
for service in services:
    base = root / service
    referenced = set(go_archives) if service == 'chain-parser-go' else set()
    for folder in ['internal', 'cmd', 'crates', 'test']:
        for path in (base / folder).rglob('*'):
            if path.suffix in ('.go', '.rs'):
                source = path.read_text()
                foreign = re.search(r'(?:\.\./)+(?:chain-parser-go|chain-parser-rust|dex-router|integration)/', source)
                if foreign:
                    raise SystemExit(f'Cross-project source/test path: {path.relative_to(root)}: {foreign.group(0)}')
                referenced.update(contract_path.findall(source))
    local = {path.name for pattern in ('*.json', '*.json.gz') for path in (base / 'test/contracts').glob(pattern)}
    if referenced != local:
        raise SystemExit(f'Test vector set mismatch: {service}; missing={sorted(referenced-local)}, unused={sorted(local-referenced)}')
    for name in sorted(referenced):
        check_copy(root / 'integration/test/contracts' / name, base / 'test/contracts' / name)
    if (base / 'contracts').exists():
        raise SystemExit(f'Protocol copies must live in common/protoc: {service}')
contract_count = len(checked)

router_wire = root / 'dex-router/crates/quote-api/tests/fixtures'
go_wire = root / 'chain-parser-go/test/fixtures/router-wire'
wire_names = (
    [f'composable_v6_snapshot_{i}.pb' for i in range(14)]
    + [f'managed_v2_vault_snapshot_{i}.pb' for i in range(3)]
    + [f'curve_meta_underlying_{i}.pb' for i in range(4)]
    + ['curve_meta_underlying_swaps.json']
)
if {path.name for path in go_wire.iterdir() if path.is_file()} != set(wire_names):
    raise SystemExit('Go Parser/Router wire fixture membership mismatch')
for name in wire_names:
    check_copy(router_wire / name, go_wire / name)

for chain, owners in [('evm', services), ('solana', ['chain-parser-rust', 'dex-router'])]:
    for service in owners:
        check_copy(root / 'integration/test' / chain / 'baseline.json', root / service / 'test/fixtures' / chain / 'baseline.json')

check_copy(root / 'integration/test/solana/rayclmm-base.json', root / 'chain-parser-rust/test/fixtures/solana/rayclmm-base.json')
check_copy(root / 'integration/test/solana/rayclmm-bitmap-base.json', root / 'chain-parser-rust/test/fixtures/solana/rayclmm-bitmap-base.json')
check_copy(root / 'integration/test/solana/rayclmm-seed-base.json', root / 'chain-parser-rust/test/fixtures/solana/rayclmm-seed-base.json')
check_copy(root / 'integration/test/solana/rayclmm-dynamic-base.json', root / 'chain-parser-rust/test/fixtures/solana/rayclmm-dynamic-base.json')

# Pinned source and derived EVM harness stay local to the Router's standalone tests.
for source, target in router_evm_files():
    if target.resolve() != target:
        raise SystemExit(f'Nonlocal Router fixture: {target.relative_to(root)}')
    check_copy(source, target)

for name in ['Pool.sol', 'Reference.sol']:
    check_copy(root / 'integration/tools/reference/velodrome-v2' / name,
               root / 'dex-router/test/fixtures/velodrome-v2' / name)

check_copy(root/'integration/tools/acceptance/solana_prepare_simulation_worker.py',root/'dex-router/test/tools/solana_prepare_simulation_worker.py')
check_copy(root/'integration/tools/acceptance/solana_wallet_worker.py',root/'dex-router/test/tools/solana_wallet_worker.py')

# The parser runs independently with its own pinned subset of SDK vectors.
router_v3 = json.loads((root / 'dex-router/test/contracts/v3-quotes.json').read_bytes())
parser_v3_path = root / 'chain-parser-go/test/contracts/v3-reducer-crossings.json'
parser_v3 = json.loads(parser_v3_path.read_bytes())
router_v3_cases = {case['name']: case for case in router_v3['cases']}
parser_v3_names = {case['name'] for case in parser_v3['cases']}
if (parser_v3['schema_version'] != router_v3['schema_version'] or parser_v3['reference'] != router_v3['reference']
        or not parser_v3_names or len(parser_v3['cases']) != len(parser_v3_names)
        or any(router_v3_cases.get(case['name']) != case for case in parser_v3['cases'])):
    raise SystemExit('Parser V3 SDK vector subset mismatch')
checked.append(str(parser_v3_path.relative_to(root)))

ethereum_source = root / 'integration/test/source/ethereum-mainnet/uniswap-v2-26355865-evidence.json'
router_header_path = root / 'dex-router/test/fixtures/ethereum-mainnet/prague-execution-header.json'
ethereum_header = json.loads(ethereum_source.read_bytes())['block']
for body_field in ('size', 'transactions', 'uncles', 'withdrawals'):
    ethereum_header.pop(body_field, None)
if json.loads(router_header_path.read_bytes()) != ethereum_header:
    raise SystemExit('Router Ethereum header fixture differs from the fixed source')
checked.append(str(router_header_path.relative_to(root)))

# Shared Rust implementation copies remain synchronized; wire types come from common/protoc.
for crate in ['domain','config','observability','kafka-transport']:
    source=root/'chain-parser-rust/crates'/crate/'src'
    target=root/'dex-router/crates'/crate/'src'
    source_files={p.relative_to(source) for p in source.rglob('*.rs')}
    target_files={p.relative_to(target) for p in target.rglob('*.rs')}
    if source_files!=target_files:raise SystemExit(f'Vendored common crate file drift: {crate}')
    for file in source_files:
        if (source/file).read_bytes()!=(target/file).read_bytes():raise SystemExit(f'Vendored common crate drift: {crate}/{file}')

for service in ['chain-parser-rust', 'dex-router']:
    for directory, children, files in os.walk(root / service):
        children[:] = [name for name in children if name != 'target']
        if 'Cargo.toml' not in files:
            continue
        path = Path(directory) / 'Cargo.toml'
        text = path.read_text()
        for sibling in services:
            if f'../{sibling}' in text:
                raise SystemExit(f'Cross-project source dependency: {path}')

# Public source evidence is copied into Go's own test tree so its tests remain
# runnable without a sibling integration checkout. Match the complete declared
# set and every byte; never relax the cross-project dependency rule above.
source_root = root / 'integration/test/source'
local_source_root = root / 'chain-parser-go/test/fixtures/source/testdata'
receipt_manifest = source_root / 'chain-receipt-vectors/manifest.json'
if not receipt_manifest.is_file():
    raise SystemExit(f'Missing source fixture: {receipt_manifest.relative_to(root)}')
manifest = json.loads(receipt_manifest.read_text())
source_files = {
    Path('chain-receipt-vectors/manifest.json'),
    Path('ethereum-mainnet/uniswap-v2-26355865-evidence.json'),
}
source_files.update(Path(name) for name in [
    'beacon-fork-handover/deneb-bootstrap.json.gz',
    'beacon-fork-handover/electra-fulu.json.gz',
    'beacon-fork-handover/fulu-rotation-bootstrap.json.gz',
    'op-mainnet-batches/authority-26453870.json.gz',
    'op-mainnet-batches/batch-26453043.json.gz',
    'op-mainnet-batches/batch-26453870.json.gz',
    'op-mainnet-batches/beacon-26453043.json.gz',
    'op-mainnet-batches/beacon-26453871.json.gz',
    'op-mainnet-batches/beacon-26454447.json.gz',
    'op-mainnet-batches/interval-26453040-26453042.json.gz',
    'op-mainnet-batches/l2-159769779-159769799.json.gz',
    'op-mainnet-batches/l2-159774755-159774778.json.gz',
    'op-mainnet-batches/origins-26453043-26453032.json.gz',
    'op-mainnet-batches/origins-26453871-26453857.json.gz',
    'op-mainnet-batches/portal-origin-26454436.json.gz',
    'op-mainnet-batches/search-head-26453871.json.gz',
    'op-mainnet-withdrawals/block-159769967.json.gz',
    'op-mainnet-withdrawals/origin-144644465.json.gz',
    'op-mainnet-withdrawals/passer-159769967.json.gz',
    'op-mainnet-withdrawals/usdc-159770518.json.gz',
])
receipt_entries = {}
for entry in manifest['files']:
    relative = Path(entry['path'])
    if relative.is_absolute() or '..' in relative.parts or not relative.parts:
        raise SystemExit('Nonlocal retained public source fixture')
    fixture = Path('chain-receipt-vectors') / relative
    if fixture in source_files:
        raise SystemExit(f'Duplicate retained public source fixture: {fixture}')
    source_files.add(fixture)
    receipt_entries[fixture] = entry
actual_sources = {p.relative_to(local_source_root) for p in local_source_root.rglob('*') if p.is_file()}
if actual_sources != source_files:
    raise SystemExit('Public source fixture membership mismatch')
for relative in sorted(source_files):
    data = check_copy(source_root / relative, local_source_root / relative)
    entry = receipt_entries.get(relative)
    if entry is not None and (len(data) != entry['bytes'] or hashlib.sha256(data).hexdigest() != entry['sha256']):
        raise SystemExit(f'Public source fixture digest mismatch: {relative}')
source_fixture_count = len(source_files)
go_fixtures = local_source_root.parent.parent
recapture = 'ethereum-historical-current-v2'
for profile, files in {
    'current-v2-public': ['manifest.json', 'responses.json.gz'],
    'current-v2-execution-public': ['manifest.json', 'responses.json.gz', 'extra-proofs.json'],
}.items():
    before = len(checked)
    pin = root / 'integration/tools/reference' / profile / 'source-metadata.json'
    local_recapture = go_fixtures / recapture / profile
    check_copy(pin, local_recapture / 'source-metadata.json')
    for name in files:
        check_copy(source_root / 'deployment-catalog/evidence' / recapture / profile / name,
                   local_recapture / name)

    # Optional copies of the original acquisition are installed together by
    # restore_current_v2_fixture.py for the dedicated original-source gates.
    original = source_root / profile
    original_local = go_fixtures / profile
    if original.exists() or original_local.exists():
        check_copy(pin, original / 'manifest.json')
        for name in files:
            check_copy(original / name, original_local / name)
    source_fixture_count += len(checked) - before

print(json.dumps({
    'passed': True,
    'contract_files': contract_count,
    'fixture_files': len(checked) - contract_count - source_fixture_count,
    'public_source_fixture_files': source_fixture_count,
    'services': len(services), 'protocol_source': 'common/protoc/proto',
}))

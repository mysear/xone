#!/usr/bin/env python3
"""Replay retained fixed-block EVM deployments with normal services."""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import subprocess
import tarfile

from r01_public_catalog import ROOT, load_json, read_blob, require
from r01_public_catalog_capture import reference, write_new
from r01_public_catalog_evm_normal import execute as execute_normal
from r01_public_catalog_evm_process import GridProbe
from r01_public_catalog_slipstream_archive import rebuild as rebuild_slipstream
from r01_public_catalog_slipstream_normal import execute as execute_slipstream

BASE = ROOT / 'integration/test/source/deployment-catalog'
TOOLS = Path(__file__).resolve().parent
HISTORY = BASE / 'evm-continuation-v2'
NORMAL = BASE / 'evm-normal-v4'
ETHEREUM_ARCHIVE = 'ethereum-uniswap-26511767.tar.gz'
LFJ_ARCHIVE = 'avalanche-lfj-v21-101598757.tar.gz'
ETHEREUM_V3_QUOTER = {
    'path': 'integration/test/source/deployment-catalog/evidence/ethereum-uniswap-v3-quoter-26511767.json',
    'sha256': 'e46c57a9592600c24338a5e21a8e5e9e242a8a931947433c6800560041c2f856',
}
ACCOUNT_ABSENCE_ARCHIVE = (
    'polygon-bsc-account-absence-2026-11-30.tar.gz',
    '8c17ebab782156d8cb4cbcd752f88e85954b64da04f37c6dae95683c2cf409a3',
)
ARCHIVES = {
    ETHEREUM_ARCHIVE: '48f6a43e8837cbb63b4a11c12164308932b7436bdd98f6680c9fbe70fa0dcdd1',
    'ethereum-uniswap-normal-26511767.tar.gz': 'c948c52ca5d11b91532b1f2b5516797202b5fc97a89144385893d04b1fa0610d',
    'ethereum-dai-weth-26511767.tar.gz': '9f815ee04c6bc756dda27bb0066a0c31284adeb987b9f1cade95b816abdff160',
    'fixed-evm-2026-11-28.tar.gz': '4f19190de2bd8da36e0c1b28cfc34544ded0f86f5170a485190b0638fbe61cf4',
    'base-v3-aerodrome-v2-63180533.tar.gz': 'a4978ab541680182016564b6ed37dd6758acc49740169611ea7bad2512280493',
    'op-arbitrum-fixed-2026-11-28.tar.gz': 'd461ed5e2c3e698d247107f3814ff1a3cce562b7957cb3e428d093047ced31f3',
    'avalanche-uniswap-v3-101597996.tar.gz': '9de2500bc750f8428d89e93cda26ee3bb09741d543cba63c65774328d950e85f',
    LFJ_ARCHIVE: 'f654014552fc0a2bad187beff4fd9adc111d40423b274b3201cd427a3bf87c35',
    'bsc-pancake-v3-136166651.tar.gz': '167e36ec2217ef40498ac0c9e6cc78aeaebcd4fa897a9aa3dfae9943075cc5fe',
}


@dataclass(frozen=True)
class Deployment:
    name: str
    chain: str
    block: str
    height: int
    amount: str
    normal: str = ''
    getter: str = ''
    probe: str = ''


BASE_BLOCK = 'anchor-iteration-ee66n2qk/base'
OP_BLOCK = 'anchor-iteration-ee66n2qk/optimism'
ETHEREUM_BLOCK = 'ethereum.2nsy6ES2'
ETHEREUM_NORMAL = 'ethereum-26511767.CorGKXrn'
DEPLOYMENTS = (
    Deployment('ethereum-uniswap-v2', 'ethereum', ETHEREUM_BLOCK, 26511767, '165056',
               f'{ETHEREUM_NORMAL}/ethereum-uniswap-v2', probe='probe-01.json'),
    Deployment('ethereum-uniswap-v3', 'ethereum', ETHEREUM_BLOCK, 26511767, '165469',
               f'{ETHEREUM_NORMAL}/ethereum-uniswap-v3', probe='probe-01.json'),
    Deployment('ethereum-uniswap-v2-dai-weth', 'ethereum', 'ethereum-dai-weth-26511767.qh03c0j2',
               26511767, '165074215811127810', 'ethereum-dai-weth-26511767', probe='probe-01.json'),
    Deployment('base-uniswap-v3', 'base', BASE_BLOCK, 63180533, '166255',
               'base-uniswap-v3-fixed-h.ustwe78e', probe='probe-01.json'),
    Deployment('base-aerodrome-v2', 'base', BASE_BLOCK, 63180533, '166299',
               'base-aerodrome-v2-fixed-h.80092axw', probe='probe-02.json'),
    Deployment('base-aerodrome-slipstream', 'base', BASE_BLOCK, 63180533, '166349'),
    Deployment('optimism-uniswap-v3', 'optimism', OP_BLOCK, 160113647, '166230',
               'optimism-uniswap-v3-160113647-indexed', probe='op-normal-indexed-probe.json'),
    Deployment('optimism-velodrome-v2', 'optimism', OP_BLOCK, 160113647, '165448',
               'optimism-velodrome-v2-160113647', probe='velo-normal-probe-02.json'),
    Deployment('arbitrum-uniswap-v3', 'arbitrum', 'anchor-iteration-ee66n2qk/arbitrum',
               528150486, '166253', 'arbitrum-uniswap-v3-fixed-h.el56r46q', probe='probe-01.json'),
    Deployment('polygon-uniswap-v3', 'polygon', 'polygon-getter-anchor.6x8jv5hh',
               98087772, '7', 'polygon-getter-proof.3q923t3l', getter='input.json'),
    Deployment('bsc-pancake-v2', 'bsc', 'bsc-v2-getter-seed.umiwliu4', 136159243,
               '55361279474212605', 'bsc-pancake-v2-finalized.pefduaif', getter='input-00.json'),
    Deployment('bsc-pancake-v3', 'bsc', 'bsc-lm-proof.CnFonFFC', 136166651,
               '55536458068512518', 'bsc-lm-proof.CnFonFFC', getter='input.json'),
    Deployment('avalanche-uniswap-v3', 'avalanche', 'avalanche-getter-anchor.43nmhr50',
               101597996, '659', 'avalanche-getter-proof.7jbwf7xl', getter='input.json'),
    Deployment('avalanche-lfj-v21', 'avalanche', 'avalanche-lfj-anchor.EbsiIkbo',
               101598757, '134', 'avalanche-lfj-proof.no6DPSRo', getter='input.json'),
)


def unpack(archive, digest, *, workspace=ROOT):
    prefix = PurePosixPath('integration/test/source/deployment-catalog')
    workspace = workspace.resolve()
    require(hashlib.sha256(archive.read_bytes()).hexdigest() == digest, 'FIXED_ARCHIVE_DIGEST')
    with tarfile.open(archive, 'r:gz') as bundle:
        for member in bundle:
            entry = PurePosixPath(member.name)
            require(not entry.is_absolute() and '..' not in entry.parts, 'FIXED_ARCHIVE_PATH')
            if not entry.is_relative_to(prefix):
                # Ancillary source-rebuild inputs in the Pancake V3 archive
                # are consumed separately and are not needed for fixed-state replay.
                continue
            if member.isdir():
                continue
            require(member.isfile(), 'FIXED_ARCHIVE_MEMBER_TYPE')
            target = workspace / entry
            require(target.resolve().is_relative_to(workspace / prefix), 'FIXED_ARCHIVE_SYMLINK')
            with bundle.extractfile(member) as reader:
                data = reader.read()
            if target.exists():
                require(target.is_file() and target.read_bytes() == data,
                        'FIXED_ARCHIVE_EXISTING_BYTES:' + member.name)
            else:
                write_new(target, data)


def invoke(args, log, timeout, cwd=ROOT, env=None):
    with log.open('xb') as output:
        subprocess.run([str(arg) for arg in args], stdout=output, stderr=subprocess.STDOUT,
                       check=True, timeout=timeout, cwd=cwd, env=env)


def replay_blocks(out, deployments=DEPLOYMENTS):
    proofs = {}
    original_cases = {}
    receipt_inputs = []
    for entry in deployments:
        if entry.block in proofs:
            continue
        block = HISTORY / entry.block
        # The Arbitrum, Base and Pancake V3 archives retain completed state
        # proofs alongside the original partial capture.
        state = 'prestate-evidence-v2.json' if (block / 'prestate-evidence-v2.json').is_file() else 'prestate-evidence.json'
        proof = out / f'{entry.name}-commitments.json'
        invoke(['node', TOOLS / 'r01_public_catalog_evm_commitments.cjs', block, '', state],
               proof, 120)
        require(load_json(proof)['passed'] is True, 'FIXED_STATE_PROOF')
        proofs[entry.block] = reference(proof)
        replay = out / f'{entry.name}-original.json'
        invoke(['python3', TOOLS / 'r01_public_catalog_evm_history.py', 'replay',
                '--directory', block], replay, 510)
        result = load_json(replay)
        require(result['passed'] is True and result['network_requests'] == 0,
                'FIXED_ORIGINAL_REPLAY')
        original_cases[entry.block] = {case['id']: case for case in result['cases']}
        receipt_inputs.append(block / 'receipt-input.json')
    receipt_log = out / 'verified-receipts.log'
    env = dict(os.environ, XONE_R01_RECEIPT_INPUTS=os.pathsep.join(map(str, receipt_inputs)))
    invoke(['go', 'test', '-count=1', '-v', './internal/chain/evm',
            '-run', '^TestPublicCatalogFixedReceiptRoot$'], receipt_log, 120,
           cwd=ROOT / 'chain-parser-go', env=env)
    require('--- PASS: TestPublicCatalogFixedReceiptRoot (' in receipt_log.read_text(),
            'FIXED_RECEIPT_REPLAY')
    return proofs, original_cases, reference(receipt_log)


def verify_ethereum_v3_quoter(quoter, report):
    forward = report['quote']
    reverse = report['reverse_quote']
    anchor = quoter['anchor']
    block = forward['body']['snapshotRef']['block']
    require(block['hash'] == anchor['hash'] and block['number_or_slot'] == anchor['height'] and
            forward['body']['quality']['candidateScope'] == [quoter['pool']],
            'FIXED_QUOTER_ANCHOR')
    directions = (
        ('WETH to USDC', report['quote_request'], forward['body']['grossBuyAmount']),
        ('USDC to WETH', reverse['request'], reverse['reply']['body']['grossBuyAmount']),
    )
    canonical = {'blockHash': anchor['hash'], 'requireCanonical': True}
    for direction, request, amount_out in directions:
        require(request['chainKey'] == anchor['chain_key'] and
                request['sellAmount'] == quoter['inputs'][direction] and
                amount_out == quoter['output_atomic_units'][direction], 'FIXED_QUOTER_AMOUNT')
        calldata = ('0xc6a5026a' + request['sellToken'][2:].zfill(64) +
                    request['buyToken'][2:].zfill(64) + f"{int(request['sellAmount']):064x}" +
                    f'{500:064x}{0:064x}')
        sources = set()
        for observation in quoter['observations']:
            if observation['direction'] != direction:
                continue
            call, response = observation['request'], observation['response']
            require(call['method'] == 'eth_call' and call['params'] == [
                {'to': '0x61ffe014ba17989e743c5f6cb21bf9697530b21e', 'data': calldata}, canonical,
            ], 'FIXED_QUOTER_REQUEST')
            require(response['id'] == call['id'] and len(response['result']) == 258 and
                    int(response['result'][:66], 16) == int(amount_out), 'FIXED_QUOTER_RESPONSE')
            sources.add(observation['endpoint'])
        require(len(sources) == 2, 'FIXED_QUOTER_TWO_SOURCES')


# These five original baselines support ExactIn. ExactOut needs the
# additional same-block state replayed by grid_parser_process.
# Reports contain per-run paths and timing. Pin the original inputs and
# capture bytes across runs, then bind the full report digest within a run.
# The BSC capture embeds the current replay directory; pin its probe instead.
V2_CAPTURES = {
    'base-aerodrome-v2': '941270fcec1f3c4e9eb3e1db24eac1fb09ea7c72a7b2b1fcce68e33e2ed4a1f4',
    'optimism-velodrome-v2': '39b1b8729a1de7508c230c8e0a1fdd4fb4185afa11477a3b4c7957b00849cef8',
    'ethereum-uniswap-v2': '2d327c513bf1ad6eead9e98f15943a2fa3423756835e9a8d910467d4d1e303d1',
    'ethereum-uniswap-v2-dai-weth': '438b3daf225eaf9df1c63d70db9e2d5933108b212a2880959559a07e4d5a9153',
    'bsc-pancake-v2': None,
}


def replay_deployment(entry, replay_paths, out, parser, router):
    result_dir = out / entry.name
    grid = GridProbe(exact_out=entry.name not in V2_CAPTURES)
    quoter = None
    if not entry.normal:
        rebuilt = replay_paths / 'slipstream-archive'
        responses = NORMAL / 'base-slipstream-dependencies.hoknqrom'
        rebuild_slipstream(
            responses / 'context-cached._mgho3yq/capture.json', HISTORY / entry.block,
            sorted(responses.glob('context-proof-*.json')) + sorted(responses.glob('ticks-proof-*.json')),
            [responses / '0x0ad08370c76ff426f534bb2affd9b5555338ee68.code.json'], rebuilt,
        )
        execute_slipstream(rebuilt / 'capture.json', replay_paths / 'slipstream-getters',
                           result_dir, parser, router, 6, grid_replay=grid)
        bound = load_json(result_dir / 'proof-bound-report.json')
        require(bound['passed'] is True and bound['router_pool_gross'] == entry.amount,
                'FIXED_SLIPSTREAM_COMPARISON')
    else:
        case = NORMAL / entry.normal
        # The LFJ fixture traverses all initialized bins in both directions.
        lfj = entry.name == 'avalanche-lfj-v21'
        if entry.getter:
            probe = replay_paths / (entry.name + '-probe.json')
            invoke(['node', TOOLS / 'r01_public_catalog_evm_readonly.cjs', case / entry.getter, probe],
                   out / (entry.name + '-getters.log'), 600 if lfj else 300)
            case = replay_paths / entry.name
            case.mkdir()
        else:
            probe = (case if (case / entry.probe).is_file() else HISTORY / entry.block) / entry.probe
        if entry.name == 'ethereum-uniswap-v3':
            quoter = json.loads(read_blob(ROOT, ETHEREUM_V3_QUOTER))
        reverse_expected = quoter['output_atomic_units']['USDC to WETH'] if quoter else None
        bound = execute_normal(case, probe, result_dir, parser, router, timeout_seconds=150,
                               reverse_expected_amount=reverse_expected, getter_timeout_seconds=600 if lfj else 180,
                               grid_replay=grid)
        require(bound['id'] == entry.name and bound['anchor']['height'] == entry.height and
                bound['status'] == 'QUALIFIED_FINITE_NORMAL_REFERENCE_DIFFERENTIAL' and
                bound['quantities']['router_pool_gross'] == entry.amount,
                'FIXED_NORMAL_COMPARISON:' + entry.name)
    report = load_json(result_dir / 'report.json')
    require(report['id'] == entry.name and report['quote']['status'] == 200 and
            report['unrecorded_rpc_requests'] == [] and report['network_requests_during_process_replay'] == 0,
            'FIXED_NORMAL_RPC_INVENTORY:' + entry.name)
    require(report['process_reverse_exact_in']['reply']['status'] == 200
            and (len(report['process_exact_out']) == 2 if grid.exact_out else 'process_exact_out' not in report),
            'FIXED_NORMAL_GRID_INCOMPLETE:' + entry.name)
    result = {'normal_report': reference(result_dir / 'report.json')}
    if quoter:
        verify_ethereum_v3_quoter(quoter, report)
        result['reverse_amount_atomic'] = reverse_expected
        result['quoter_observations'] = ETHEREUM_V3_QUOTER
    return result


def main():
    cli = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    cli.add_argument('--lfj-only', action='store_true', help='Replay only Avalanche LFJ v2.1 at height 101598757')
    cli.add_argument('--out', type=Path, required=True)
    cli.add_argument('--parser-bin', type=Path, required=True)
    cli.add_argument('--router-bin', type=Path, required=True)
    args = cli.parse_args()
    parser, router = args.parser_bin.resolve(), args.router_bin.resolve()
    for binary in (parser, router):
        require(binary.is_relative_to(ROOT) and binary.is_file() and os.access(binary, os.X_OK),
                'FIXED_REPLAY_BINARY:' + str(binary))
    out = args.out.resolve()
    require(out.is_relative_to(ROOT / 'integration/artifacts/local') and
            out.name.startswith('r01-public-') and not out.exists(), 'FIXED_REPLAY_OUTPUT')
    compiler = load_json(ROOT / 'integration/config/r01-evm-helper-compiler.json')
    read_blob(ROOT, compiler['blob'])
    deployments = DEPLOYMENTS
    if args.lfj_only:
        deployments = tuple(entry for entry in DEPLOYMENTS if entry.name == 'avalanche-lfj-v21')
        require(len(deployments) == 1, 'FIXED_LFJ_DEPLOYMENT')
    for filename in ([LFJ_ARCHIVE] if args.lfj_only else ARCHIVES):
        unpack(BASE / 'evidence' / filename, ARCHIVES[filename])
    replay_paths = NORMAL / out.name
    require(not replay_paths.exists(), 'FIXED_REPLAY_WORKSPACE')
    out.mkdir(parents=True)
    replay_paths.mkdir()
    if not args.lfj_only:
        signed_swap_log = out / 'ethereum-uniswap-v3-signed-swap.log'
        signed_swap_test = 'TestUniswapV3MinedMainnetReverseSwap'
        invoke(['go', 'test', '-race', '-count=1', '-v', './internal/chain/evm',
                '-run', f'^{signed_swap_test}$'], signed_swap_log, 120, cwd=ROOT / 'chain-parser-go')
        require(f'--- PASS: {signed_swap_test} (' in signed_swap_log.read_text(),
                'FIXED_SIGNED_SWAP_REPLAY')
    proofs, original_cases, receipts = replay_blocks(out, deployments)
    entries = []
    for entry in deployments:
        original = original_cases[entry.block][entry.name]
        require(original['passed'] and original['actual_net_recipient'] == entry.amount,
                'FIXED_REFERENCE_DELTA:' + entry.name)
        entries.append({'id': entry.name, 'chain': entry.chain, 'height': entry.height,
                        'amount_atomic': entry.amount, 'state_proof': proofs[entry.block],
                        **replay_deployment(entry, replay_paths, out, parser, router)})
    report = {'passed': True, 'scope': 'fixed_block_gross_recipient_differential', 'receipts': receipts}
    if args.lfj_only:
        report['scope'] = 'avalanche_lfj_v21_only_fixed_block_gross_recipient_differential'
    else:
        report['ethereum_uniswap_v3_signed_swap_replay'] = reference(signed_swap_log)
    report['deployments'] = entries
    write_new(out / 'fixed-replay-report.json', (json.dumps(report, indent=2) + '\n').encode())


if __name__ == '__main__':
    main()

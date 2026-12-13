"""Offline op-geth cross-check of the historical OP Type 2 fee report."""
import gzip
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory

from op_chain_cost_vectors import COMMIT, ROOT, SOURCE, digest, original_inputs, require


FIXTURES = ROOT / 'chain-parser-go/test/fixtures/native-catalog-replay'
RUNNER = Path(__file__).parent / 'reference/op_historical_fees.go'
CASES = [
    ('base', 8453, 65027083, 7, 8, 0, 'a8203a8338e964bfa0acb90ac2f05badc03bb46a4917a4954d0cb0dbeab1dc3a'),
    ('optimism', 10, 160298309, 76, 85, 21, '141989de2c17ded11ad9cc8ca26371c3c63448bdcb57416f00e1836075ea21e4'),
]


def reference(inputs):
    original_inputs()
    with TemporaryDirectory(prefix='op-historical-') as tmp:
        module = Path(tmp)
        shutil.copyfile(RUNNER, module / 'main.go')
        (module / 'go.mod').write_text(
            'module xone-op-historical\n\ngo 1.24.0\n\nrequire github.com/ethereum/go-ethereum v0.0.0\n\n'
            f'replace github.com/ethereum/go-ethereum => {json.dumps(str(SOURCE))}\n')
        env = dict(os.environ, GOWORK='off', GOPROXY='off', GOSUMDB='off', GOTOOLCHAIN='local')
        run = subprocess.run(['go', 'run', '-mod=mod', '.'], cwd=tmp, env=env, timeout=240,
                             input=json.dumps(inputs), capture_output=True, text=True)
        require(run.returncode == 0, 'op-geth historical reference failed: ' + run.stderr[:800])
        return json.loads(run.stdout)


def observe(archive, prefix, chain):
    block = archive[prefix + 'full_block']
    txs = block['transactions']
    deposit = txs[0]
    require(deposit['type'] == '0x7e', 'Missing attributes deposit')
    inputs = dict(chain=chain, baseFee=block['baseFeePerGas'], deposit=deposit['input'], rows=[])
    receipts = []
    cumulative = 0
    for i, (tx, r) in enumerate(zip(txs, archive[prefix + 'receipts'], strict=True)):
        gas = int(r['cumulativeGasUsed'], 16) - cumulative
        cumulative += gas
        require(gas > 0 and hex(gas) == r['gasUsed'] and tx['hash'] == r['transactionHash']
                and tx['type'] == r['type'] and r['transactionIndex'] == hex(i), 'Receipt mismatch')
        if tx['type'] == '0x2':
            inputs['rows'].append(dict(tx=tx, hash=tx['hash'], gas=gas, **{'from': r['from']}))
            receipts.append(r)
    require(cumulative == int(block['gasUsed'], 16), 'Block gas mismatch')
    return inputs, [block['hash'], deposit['hash'], deposit['sourceHash']], receipts


def audit(observation, fees, sample, case):
    _, identity, receipts = observation
    name, chain, height, target, count, reverted, _ = case
    require(sample['network'] == name and sample['height'] == height and sample['hash'] == identity[0]
            and int(sample['chainId'], 16) == chain, 'Unexpected archive')
    require(len(receipts) == count and sum(r['status'] == '0x0' for r in receipts) == reverted,
            'Unexpected Type 2 coverage')
    rows, costs = [], None
    for r, charge in zip(receipts, fees, strict=True):
        require(charge['L1'] == r['l1Fee'] and charge['L1GasUsed'] == r['l1GasUsed']
                and charge['Price'] == r['effectiveGasPrice'], 'op-geth receipt fees differ')
        rows.append([r['transactionHash'], r['status'], r['gasUsed'], charge['Price'],
                     charge['L1'], charge['L1GasUsed'], charge['Total']])
        if int(r['transactionIndex'], 16) == target:
            require(r['status'] == '0x1' and sample['swap']['transactionHash'] == r['transactionHash']
                    and sample['swap']['txIndex'] == target, 'Target swap mismatch')
            gas, price = int(r['gasUsed'], 16), int(charge['Price'], 16)
            costs = dict(gasUsed=str(gas), effectiveGasPriceWei=str(price), executionWei=str(gas * price),
                         l1DataWei=str(int(charge['L1'], 16)), operatorWei='0', totalWei=charge['Total'])
    evidence = hashlib.sha256(json.dumps([*identity, rows], separators=(',', ':')).encode()).hexdigest()
    require(costs and costs == sample['transactionFees'] and evidence == sample['feeEvidenceSha256'],
            'Historical fee report differs from op-geth')
    return dict(network=name, height=height, type2=count, reverted=reverted, feeEvidenceSha256=evidence,
                totalWei=str(sum(int(row[-1]) for row in rows)), targetFees=costs)


def main(path):
    report = json.loads(Path(path).read_text())
    require(report['passed'] is True and len(report['blocks']) == len(CASES), 'Incomplete report')
    observations = []
    for name, chain, height, _, _, _, sha in CASES:
        path = FIXTURES / f'{name}-v2-swaps-{height}.json.gz'
        require(digest(path) == sha, 'Archive digest mismatch')
        with gzip.open(path) as source:
            archive = json.load(source)
        observations.extend(observe(archive, prefix, chain) for prefix in ('', 'peer_'))
    outputs = reference([row[0] for row in observations])
    require(len(outputs) == len(observations), 'Reference output incomplete')
    blocks = []
    for i, (sample, case) in enumerate(zip(report['blocks'], CASES, strict=True)):
        primary, peer = [audit(observations[j], outputs[j], sample, case) for j in (2*i, 2*i+1)]
        require(primary == peer, 'Historical sources disagree')
        blocks.append(primary)
    print(json.dumps(dict(passed=True, opGeth=COMMIT, blocks=blocks)))


if __name__ == '__main__':
    main(sys.argv[1])

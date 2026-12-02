#!/usr/bin/env python3
"""Normal historical OP HTTP build -> fixed local wallet -> owned worker.

Both signing and the independent full Router transition use the pinned original
client. All network requests target the local harness; no transaction is sent.
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
from op_bound_vectors import ROOT, RUNNER, SOURCE, digest, original_inputs, require

SIGNER = ROOT / 'integration/tools/acceptance/reference/op_api_sign.go'


def prepare(directory):
    directory = Path(directory).resolve()
    directory.mkdir(parents=True, exist_ok=False)
    refs = original_inputs()
    refs[str(SIGNER.relative_to(ROOT))] = digest(SIGNER)
    refs[str(RUNNER.relative_to(ROOT))] = digest(RUNNER)
    binaries = {}
    for name in ['signer', 'transition']:
        module = directory / name
        module.mkdir()
        source = SIGNER.read_text() if name == 'signer' else RUNNER.read_text()
        if name == 'transition':
            require(source.count('if len(inputs) != 448 {') == 1, 'Original wrapper input guard changed')
            source = source.replace('if len(inputs) != 448 {', 'if len(inputs) != 1 {')
        (module / 'main.go').write_text(source)
        (module / 'go.mod').write_text('module xone-op-api-' + name + '\n\ngo 1.24.0\n\nrequire github.com/ethereum/go-ethereum v0.0.0\n\nreplace github.com/ethereum/go-ethereum => ' + str(SOURCE) + '\n')
        binary = module / 'runner'
        result = subprocess.run(['go', 'build', '-mod=mod', '-o', str(binary), '.'], cwd=module, capture_output=True, text=True, timeout=180)
        (module / 'build.log').write_text(result.stdout + result.stderr)
        require(result.returncode == 0, 'Original API runner build failed: ' + result.stderr[-1000:])
        for path in [module / 'main.go', module / 'go.mod', module / 'go.sum', module / 'build.log', binary]:
            refs[str(path.relative_to(ROOT))] = digest(path)
        binaries[name] = binary
    return binaries, refs


def original(binary, value):
    result = subprocess.run([str(binary)], input=json.dumps(value), capture_output=True, text=True, timeout=30)
    require(result.returncode == 0, 'Original runner rejected normal HTTP transaction: ' + result.stderr[-1000:])
    return json.loads(result.stdout)


def write(path, value):
    path.write_text(json.dumps(value, indent=2) + '\n')


def export_validated_sources(bank, traces, execution_vectors, sources, *, jovian_vectors=None, include_karst=False):
    """Export OP cases from independently validated, regenerated V2 evidence."""
    require(not include_karst or jovian_vectors is not None, 'Karst export requires Jovian vectors')
    bank, traces, execution_vectors, sources = (
        Path(path).resolve() for path in (bank, traces, execution_vectors, sources)
    )
    bank_sha = digest(bank)
    vectors_sha = digest(execution_vectors)
    validator = ROOT / 'integration/tools/reference/v2-complete/validate.cjs'
    subprocess.run([
        'node', '-e',
        "const [validator, bank, traceDir] = process.argv.slice(1);"
        "require(validator).validate(JSON.parse(require('fs').readFileSync(bank)), {traceDir});",
        str(validator), str(bank), str(traces),
    ], cwd=ROOT, check=True, timeout=120)
    require(digest(bank) == bank_sha, 'V2 bank changed during independent validation')
    env = dict(
        os.environ, XONE_OP_VALIDATED_V2_BANK=str(bank),
        XONE_OP_VALIDATED_V2_BANK_SHA256=bank_sha,
        XONE_OP_EXECUTION_VECTORS=str(execution_vectors),
    )
    cargo = [
        'cargo', '+1.90.0', 'test', '--locked', '--manifest-path', 'dex-router/Cargo.toml',
        '-p', 'xone-simulation', '--test', 'op_bound',
    ]
    report = dict(bank_sha256=bank_sha, execution_vectors_sha256=vectors_sha)
    with tempfile.TemporaryDirectory(prefix='xone-op-api-export-') as temporary:
        directory = Path(temporary)
        historical = directory / 'historical.json'
        env['XONE_OP_API_INPUTS'] = str(historical)
        subprocess.run(
            cargo + ['export_original_op_bound_inputs_for_normal_op_api_sources', '--', '--ignored'],
            cwd=ROOT, env=env, check=True, timeout=240,
        )
        rows = json.loads(historical.read_bytes())
        if jovian_vectors is not None:
            from op_jovian_vectors import audit
            jovian_vectors = Path(jovian_vectors).resolve()
            jovian_sha = digest(jovian_vectors)
            audit(json.loads(jovian_vectors.read_bytes())['cases'])
            env['XONE_OP_JOVIAN_VECTORS'] = str(jovian_vectors)
            rules = ['jovian', 'karst'] if include_karst else ['jovian']
            for rule in rules:
                output = directory / f'{rule}.json'
                env[f'XONE_OP_{rule.upper()}_API_INPUTS'] = str(output)
                subprocess.run(
                    cargo + [f'export_original_op_bound_inputs_for_{rule}_normal_api_sources', '--', '--ignored'],
                    cwd=ROOT, env=env, check=True, timeout=240,
                )
                rows.extend(json.loads(output.read_bytes()))
            require(digest(jovian_vectors) == jovian_sha, 'Original Jovian vectors changed during export')
            report['jovian_vectors_sha256'] = jovian_sha
    require(digest(execution_vectors) == vectors_sha, 'Original execution vectors changed during export')
    write(sources, rows)
    return dict(report, sources_sha256=digest(sources))


def run(binary, sources, runners, output, maximum_groups=None, *, scoped_karst=False, valuation_configs=None, candidate_cost_max_plans=None):
    binary = Path(binary).resolve(strict=True)
    output = Path(output).resolve()
    output.mkdir(parents=True, exist_ok=False)
    sources = json.loads(Path(sources).read_bytes())
    forks={r['request']['fixture']['execution_environment']['fork'] for r in sources}
    if scoped_karst: require(forks=={'op-karst'} and maximum_groups is None, 'Scoped Karst source scope changed')
    expected = 4 if scoped_karst else 36 if 'op-karst' in forks else 32 if 'op-jovian' in forks else 28
    require(len(sources) == expected and len({r['id'] for r in sources}) == expected, 'Normal API source matrix changed')
    groups = {}
    for source in sources:
        prefix, mode = source['id'].rsplit('-', 1)
        groups.setdefault(prefix, {})[mode] = source
    require(len(groups) == expected // 2 and all(set(v) == {'in', 'out'} for v in groups.values()), 'Normal API build mode coverage changed')
    rows, rejected = [], 0
    binary_sha = digest(binary)
    with tempfile.TemporaryDirectory(prefix='xone-op-api-http-') as temp:
        staged = Path(temp) / binary.name
        shutil.copy2(binary, staged)
        require(digest(staged) == binary_sha == digest(binary), 'Harness changed while staging')
        for group_index, (prefix, modes) in enumerate(groups.items()):
            if maximum_groups is not None and group_index >= maximum_groups:
                break
            group = output / prefix
            group.mkdir()
            source_path = group / 'source.json'
            write(source_path, modes['in']['request'])
            env = {k: v for k, v in os.environ.items() if not k.startswith('XONE_EVM_') and k != 'XONE_OP_API_SOURCE'}
            env.pop('XONE_NATIVE_VALUATION_CONFIG',None)
            env.pop('XONE_CANDIDATE_COST_MAX_PLANS',None)
            env.pop('XONE_CANDIDATE_COST_CORPUS',None)
            if candidate_cost_max_plans is not None:env['XONE_CANDIDATE_COST_MAX_PLANS']=str(candidate_cost_max_plans)
            if valuation_configs is not None: env['XONE_NATIVE_VALUATION_CONFIG']=str(Path(valuation_configs[prefix]).resolve())
            env['XONE_OP_API_SOURCE'] = str(source_path)
            info_path = group / 'info.json'
            with (group / 'process.log').open('wb') as log:
                process = subprocess.Popen([str(staged), str(info_path)], cwd=ROOT, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
                try:
                    deadline = time.monotonic() + 30
                    while not info_path.exists():
                        require(process.poll() is None, 'OP HTTP harness exited: ' + (group / 'process.log').read_text()[-1500:])
                        require(time.monotonic() < deadline, 'OP HTTP harness readiness timeout')
                        time.sleep(.05)
                    info = json.loads(info_path.read_bytes())
                    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

                    def post(path, body=None, auth=True):
                        headers = {'Content-Type': 'application/json'}
                        if auth:
                            headers['Authorization'] = 'Bearer ' + info['token']
                        data = b'' if body is None else json.dumps(body).encode()
                        try:
                            with opener.open(urllib.request.Request(info['api'] + path, data=data, headers=headers), timeout=20) as response:
                                return response.status, json.load(response)
                        except urllib.error.HTTPError as error:
                            return error.code, json.loads(error.read())

                    for mode, source in modes.items():
                        directory = group / mode
                        directory.mkdir()
                        status, quote = post('/v1/quote' if mode == 'in' else '/v1/quote-exact-out', info['request'] if mode == 'in' else info['exactOutRequest'])
                        write(directory / 'quote.json', quote)
                        require(status == 200, 'Normal OP quote failed: ' + json.dumps(quote))
                        qid = quote['quoteId']
                        status, denied = post(f'/v1/quotes/{qid}/build', auth=False)
                        require(status == 401 and denied['error'] == 'UNAUTHORIZED', 'Build authentication changed')
                        status, built = post(f'/v1/quotes/{qid}/build')
                        write(directory / 'build.json', built)
                        require(status == 200, 'Normal OP build failed: ' + json.dumps(built))
                        require(built['purpose'] == 'LOCAL_HISTORICAL_OP_SIGNED_SIMULATION' and built['ready'] is False and built['completeChainFeeNative'] is None, 'Unsigned template claimed full chain fee or production readiness')
                        require(built['quoteId'] == qid and built['planHash'] == quote['planHash'] and built['verified'] is False and built['submitted'] is False, 'Build quote binding changed')
                        signed = original(runners['signer'], built['rpcTransaction'])
                        write(directory / 'signed.json', signed)
                        negative_results = []
                        old = source['request']['op_user']
                        old_signature = dict(transactionHash=old['transaction_hash'], signedWire=old['signed_wire'])
                        for bad_body in [{'signedOpTransaction': old_signature}, None, {'signedOpTransaction': dict(signed, attributesCalldata='0x')}, {'gasPrice': '0'}, {'signedOpTransaction': dict(signed, transactionHash='0x' + '00' * 32)}, {'signedOpTransaction': dict(signed, signedWire=signed['signedWire'][:-2])}]:
                            status, failed = post(f'/v1/quotes/{qid}/simulate', bad_body)
                            require(status >= 400 and 'error' in failed and 'outcome' not in failed, 'Malformed or unbound OP request yielded evidence')
                            negative_results.append(dict(status=status, response=failed))
                            write(directory / 'negative-requests.json', negative_results)
                            rejected += 1
                        simulation_started = time.monotonic()
                        status, simulation = post(f'/v1/quotes/{qid}/simulate', {'signedOpTransaction': signed})
                        write(directory / 'simulation.json', simulation)
                        write(directory / 'simulation-timing.json', dict(status=status, elapsed_seconds=time.monotonic()-simulation_started))
                        require(status == 200, 'Normal signed OP simulation failed: ' + json.dumps(simulation))
                        require(simulation['bindingHash'] == built['bindingHash'] and simulation['transaction'] == built['transaction'], 'Signed simulation differs from built BOUND calldata')
                        require(simulation['quoteId'] == qid and simulation['planHash'] == quote['planHash'] and simulation['bundleHash'] == built['bundleHash'] == info['bundleHash'], 'Normal OP source/quote binding changed')
                        require(simulation['verification'] == dict(level='LOCAL_SIGNED_HISTORICAL_OP_EXECUTED', success=True, verified=False) and simulation['verified'] is False, 'Historical execution promoted to production')
                        require(simulation['workerHash'] == binary_sha, 'Actual worker binary identity changed')
                        request = source['request']
                        context = request['bound']['plan']['context'] if request.get('bound') is not None else request['exact_out_bound']['plan']['context']
                        reference_input = dict(id=source['id'], rule=request['fixture']['execution_environment']['fork'][3:], fixture=request['fixture'], signed_wire=signed['signedWire'][2:], transaction_hash=signed['transactionHash'], caller=context['caller'], token_in=context['sell_token'], token_out=context['buy_token'], recipient=context['recipient'])
                        reference = original(runners['karst_transition'] if reference_input['rule']=='karst' else runners['transition'], [reference_input])[0]
                        if reference_input['rule']=='karst': require(reference['accepted'] is True and reference['failed'] is False, 'Original full Karst engine rejected normal Router')
                        outcome = simulation['outcome']
                        fees, costs = outcome['op_fees'], simulation['costs']
                        require(outcome['execution']['gas_used'] == reference['gas_used'] and outcome['actual_input_consumed'] == reference['spent'] and outcome['actual_buy_amount'] == reference['bought'], 'Normal OP Gas or actual Token transfers differ from original client')
                        require(fees['transaction_hash'] == signed['transactionHash'] and outcome.get('native_fees') is None, 'OP fee identity or burn scope changed')
                        before = {a['address'].lower(): a['balance'] for a in request['fixture']['accounts']}
                        for owner, balances in fees['accounts'].items():
                            require(balances['before'] == before[owner] and balances['after'] == reference['accounts'][owner]['balance'], 'Normal OP fee balances differ from source/original client')
                        fee = fees['chain_cost']
                        require(fee['l1_data_fee'] == reference['l1_fee'] and fee['operator_fee'] == reference['operator_fee'], 'Normal OP L1/operator fee differs from original client')
                        require(int(fee['execution_fee']) + int(fee['l1_data_fee']) + int(fee['operator_fee']) == int(fee['gross_charge']), 'Normal OP gross charge is not conserved')
                        reserve = built['preSignatureFeeReserve']
                        require(reserve['bindingHash'] == built['bindingHash']
                                and reserve['scope'] == 'UNSIGNED_OP_CALL_TEMPLATE_WITH_FIXED_FIELDS'
                                and reserve['rollupAttributesSha256'] == fee['attributes_sha256']
                                and len(bytes.fromhex(reference_input['signed_wire'])) <= reserve['maximumSignedEnvelopeBytes'],
                                'OP reserve must cover the signed envelope of the same template')
                        execution_max = int(reserve['maximumExecutionFeeNative'])
                        data_max = int(reserve['maximumL1DataFeeNative'])
                        operator_max = int(reserve['maximumOperatorFeeNative'])
                        total_max = int(reserve['maximumTotalFeeNative'])
                        payer = built['transaction']['from'].lower()
                        require(execution_max == int(built['maximumExecutionReserveNative'])
                                and data_max >= int(reference['l1_fee'])
                                and operator_max == int(fee['operator_gas_limit_reserve'])
                                and total_max == execution_max + data_max + operator_max
                                and total_max >= int(fee['maximum_funding'])
                                and reserve['sourceBalanceCoversUpperBound'] == (int(before[payer]) >= total_max),
                                'OP signed fees or funding exceed the template reserve')
                        require(costs['nativeKnownSubtotal'] == fee['gross_charge'] and costs['payerNetNativeDebit'] == fees['payer_cost']['net_native_debit'], 'Parent costs differ from audited source')
                        require(costs['sourceEvidence'] == dict(
                            kind='AUDITED_SIGNED_OP_TRANSACTION',
                            transactionHash=signed['transactionHash'],
                            receiptHash=outcome['receipt_hash'],
                            sourceFixtureHash=outcome['source_fixture_hash'],
                            signedEnvelopeSha256=hashlib.sha256(bytes.fromhex(reference_input['signed_wire'])).hexdigest(),
                            rollupAttributesSha256=hashlib.sha256(bytes.fromhex(request['op_user']['attributes_calldata'].removeprefix('0x'))).hexdigest(),
                        ), 'Published fees detached from signed envelope or audited receipt')
                        require(simulation['fees'] == dict(
                            evmGasUsed=reference['gas_used'],
                            gasPriceWei=fee['effective_gas_price'],
                            evmFeeWei=fee['execution_fee'],
                            l1DataFeeWei=reference['l1_fee'],
                            operatorFeeWei=reference['operator_fee'],
                            totalChargedWei=fee['gross_charge'],
                            payerNetDebitWei=fees['payer_cost']['net_native_debit'],
                            chainFeeCompleteness='SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION',
                        ), 'Signed transaction fee total differs from audited execution')
                        require(costs['parentFeeAuditReads'] > 0 and costs['totalUsage']['reads'] == outcome['usage']['reads'] + costs['parentFeeAuditReads'], 'Parent source reads omitted from aggregate budget')
                        require(costs['totalUsage']['read_bytes'] == outcome['usage']['read_bytes'] + costs['parentFeeAuditReadBytes'], 'Parent source bytes omitted from aggregate budget')
                        require(all(costs[key] is None for key in ['totalNativeEstimate', 'approvalNative', 'netBuyAmountEstimate', 'netSellAmountEstimate']), 'Unknown quote economic cost fabricated')
                        write(directory / 'original-input.json', reference_input)
                        write(directory / 'original.json', reference)
                        rows.append(dict(id=source['id'], quote_kind=simulation['quoteKind'], gas_used=reference['gas_used'],
                                         artifacts={str(p.relative_to(output)): digest(p) for p in directory.glob('*.json')}))
                finally:
                    if process.poll() is None:
                        os.killpg(process.pid, signal.SIGINT)
                        try:
                            process.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            os.killpg(process.pid, signal.SIGKILL)
                            process.wait()
            require(process.returncode == 0, 'OP HTTP harness did not cleanly exit')
        require(digest(binary) == digest(staged) == binary_sha, 'Actual normal API binary changed during run')
    require(len(rows) == (expected if maximum_groups is None else maximum_groups * 2), 'Actual normal API scenario count changed')
    report = dict(passed=True, cases=rows, actual_worker_executions=len(rows), rejected_requests=rejected,
                  harness_sha256=binary_sha, publicTransactionsSubmitted=False, production_ready=False,
                  all_requested_features_complete=False, scope='NORMAL_HTTP_SIGNED_LOCAL_HISTORICAL_OP_NOT_TRUSTED_BANK_OR_CURRENT_VM')
    write(output / 'report.json', report)
    return report


if __name__ == '__main__':
    import sys
    if sys.argv[1:2] == ['--export-validated-sources']:
        import argparse
        parser = argparse.ArgumentParser(prog=f'{sys.argv[0]} --export-validated-sources')
        for name in ('bank', 'traces', 'execution_vectors', 'sources'):
            parser.add_argument(name, type=Path)
        parser.add_argument('--jovian-vectors', type=Path)
        parser.add_argument('--include-karst', action='store_true')
        print(json.dumps(export_validated_sources(**vars(parser.parse_args(sys.argv[2:])))))
    else:
        require(len(sys.argv) in [6, 8], 'Expected HARNESS SOURCES SIGNER TRANSITION OUTPUT [--karst-transition RUNNER]')
        runners = dict(signer=Path(sys.argv[3]), transition=Path(sys.argv[4]))
        if len(sys.argv) == 8:
            require(sys.argv[6] == '--karst-transition', 'Unknown OP HTTP runner option')
            runners['karst_transition'] = Path(sys.argv[7])
        run(Path(sys.argv[1]), Path(sys.argv[2]), runners, Path(sys.argv[5]))

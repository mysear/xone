#!/usr/bin/env python3
"""Exercise actual HTTP -> owned worker -> original Router dynamic fees locally."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[3]


def require(value, message):
    if not value:
        raise RuntimeError(message)


def check_cached_quote(original, cached, requested_ms):
    """For quotes without HEAD policy only the response-time age may change."""
    timestamp = original['snapshotRef']['block']['timestamp_ms']
    first, current = original['stateAgeMs'], cached['stateAgeMs']
    require(type(first) is int and type(current) is int
            and 0 <= first <= max(0, requested_ms - timestamp)
            <= current <= max(0, time.time_ns() // 1_000_000 - timestamp),
            'Cached quote age does not match the snapshot and request time')
    require(cached['finality'] == 'UNKNOWN' and cached['validity']['maxBlock'] is None
            and all(cached[key] is None for key in ('observedHead', 'observedAtMs', 'stateAgeBlocks')),
            'Unobserved quote claimed a chain head or finality')
    require(json.dumps(cached | {'stateAgeMs': first}, sort_keys=True)
            == json.dumps(original, sort_keys=True), 'Cached quote changed beyond its age')


def sha(path):
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


def run(binary, output, *, exact_out=False, path_case=None, prepared_mode=None, native_alias=False, legacy=False, valuation_config=None):
    require(not (legacy and prepared_mode is not None), 'Legacy harness covers diagnostic bound execution, not type-2 preparation')
    output = output.resolve()
    output.mkdir(parents=True, exist_ok=False)
    binary = binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix='xone-evm-fee-http-') as directory:
        staged = Path(directory) / binary.name
        digest = sha(binary)
        shutil.copy2(binary, staged)
        require(sha(staged) == digest == sha(binary), 'Harness changed while staging')
        info_path = output / 'info.json'
        with (output / 'process.log').open('wb') as log:
            env = dict(os.environ)
            env.pop('XONE_EVM_PATH_CASE', None)
            env.pop('XONE_EVM_PREPARED_HTTP', None)
            env.pop('XONE_EVM_COINBASE_ALIAS', None)
            env.pop('XONE_EVM_LEGACY_FEE', None)
            env.pop('XONE_NATIVE_VALUATION_CONFIG', None)
            if valuation_config is not None:env['XONE_NATIVE_VALUATION_CONFIG']=str(Path(valuation_config).resolve())
            if legacy:env['XONE_EVM_LEGACY_FEE']='1'
            if native_alias:env['XONE_EVM_COINBASE_ALIAS']='1'
            if prepared_mode is not None: env['XONE_EVM_PREPARED_HTTP']=prepared_mode
            if path_case is not None: env['XONE_EVM_PATH_CASE'] = path_case
            process = subprocess.Popen([str(staged), str(info_path)], cwd=ROOT, env=env,
                                       stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                deadline = time.monotonic() + 30
                while not info_path.exists():
                    require(process.poll() is None, 'HTTP harness exited before readiness')
                    require(time.monotonic() < deadline, 'HTTP harness readiness timeout')
                    time.sleep(0.05)
                info = json.loads(info_path.read_bytes())
                opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

                def post(path, body, authenticated=True):
                    headers = {'Content-Type': 'application/json'}
                    if authenticated:
                        headers['Authorization'] = 'Bearer ' + info['token']
                    data = b'' if body is None else json.dumps(body).encode()
                    request = urllib.request.Request(info['api'] + path, data=data, headers=headers)
                    try:
                        with opener.open(request, timeout=20) as response:
                            return response.status, json.load(response)
                    except urllib.error.HTTPError as error:
                        raw = error.read()
                        try: value = json.loads(raw)
                        except ValueError: value = {'error': raw.decode(errors='replace')[:512]}
                        return error.code, value

                status, denied = post('/v1/quotes/missing/simulate', None, False)
                require(status == 401 and denied['error'] == 'UNAUTHORIZED', 'Authentication boundary changed')
                request = info['exactOutRequest'] if exact_out else info['request']
                quote_path = '/v1/quote-exact-out' if exact_out else '/v1/quote'
                status, quote = post(quote_path, request)
                require(status == 200, 'Quote failed: ' + json.dumps(quote))
                quote_id = quote['quoteId']
                status, invalid = post(f'/v1/quotes/{quote_id}/simulate', {'gasPrice': '0'})
                require(status >= 400, 'Simulation accepted a caller fee override')
                if valuation_config is not None:
                    status, invalid_price = post(f'/v1/quotes/{quote_id}/simulate', {'nativeTokenPrice':'0'})
                    require(status >= 400 and 'outcome' not in invalid_price, 'Simulation accepted a caller price override')
                    (output/'caller-price-rejection.json').write_text(json.dumps(invalid_price,indent=2)+'\n')
                preparation = None
                simulate_path = f'/v1/quotes/{quote_id}/simulate'
                if prepared_mode is not None:
                    fee_request = dict(gas_limit='7000000',max_fee_per_gas=info['maxFeePerGas'],
                        max_priority_fee_per_gas='1',max_network_fee=str(7000000*int(info['maxFeePerGas'])))
                    status, preparation = post(f'/v1/quotes/{quote_id}/prepare-evm',fee_request)
                    require(status==200 and preparation.get('ready') is True,'RPC preparation failed: '+json.dumps(preparation))
                    (output/'preparation.json').write_text(json.dumps(preparation,indent=2)+'\n')
                    simulate_path=f'/v1/quotes/{quote_id}/preparations/{preparation["preparationHash"]}/simulate-evm'
                    status, bad_override = post(simulate_path,{'nonce':'0'})
                    require(status>=400,'Prepared simulation accepted request override')
                status, result = post(simulate_path, None)
                if prepared_mode=='bank-mismatch':
                    require(status==422 and result.get('error')=='SIMULATION_OBSERVATION_MISMATCH',
                            'Wrong RPC funding was accepted by independent bank: '+json.dumps(result))
                    report=dict(passed=True,quote_kind='EXACT_OUT' if exact_out else 'EXACT_IN',
                        controlled_funding_mismatch_rejected=True,harness_sha256=digest,
                        publicTransactionsSubmitted=False,production_ready=False,all_requested_features_complete=False)
                    (output/'rejection.json').write_text(json.dumps(result,indent=2)+'\n')
                    (output/'report.json').write_text(json.dumps(report,indent=2)+'\n')
                    print(json.dumps(report),flush=True)
                    return report
                require(status == 200, 'Actual worker simulation failed: ' + json.dumps(result))
                (output / 'quote.json').write_text(json.dumps(quote, indent=2) + '\n')
                (output / 'simulation.json').write_text(json.dumps(result, indent=2) + '\n')
                fees = result['fees']
                native = result['outcome']['native_fees']
                gas = int(fees['evmGasUsed'])
                base = int(info['executionBaseFee'])
                maximum = int(info['maxFeePerGas'])
                effective = maximum if legacy else base + min(1, maximum - base)
                require(effective == maximum if legacy else effective < maximum, 'Declared legacy gas price/dynamic cap semantics changed')
                require(fees['gasPriceWei'] == str(effective), 'API reports cap instead of effective price')
                require(fees['evmFeeWei'] == native['execution_fee'] == str(gas * effective), 'Execution fee mismatch')
                require(native['base_fee_burned'] == str(gas * base), 'Base fee burn mismatch')
                require(native['priority_fee_paid'] == str(gas * (effective - base)), 'Priority fee mismatch')
                if native_alias:
                    require(info['counterfactualCoinbaseAlias'] is True,'Alias environment not explicitly declared')
                    require(native['caller_before']==native['coinbase_before'] and native['caller_after']==native['coinbase_after'], 'Alias account snapshots disagree')
                    require(int(native['caller_before'])-int(native['caller_after'])==gas*base,'Alias payer charged its own priority twice')
                else:
                    require(int(native['caller_before']) - int(native['caller_after']) == gas * effective,
                            'Measured caller debit differs')
                    require(int(native['coinbase_after']) - int(native['coinbase_before']) == gas * (effective-base),
                            'Measured coinbase credit differs')
                require(result['transactionContext']['gas_price'] == str(maximum), 'Original maximum commitment lost')
                require(result['transactionContext'].get('max_priority_fee_per_gas') == (None if legacy else '1'), 'Original fee model/priority commitment lost')
                require(result['verification']['success'] is True and result['verified'] is False,
                        'Replay success or authority changed')
                require(result['authority'] == 'PROVIDED_LOCAL_STATE'
                        and fees['chainFeeCompleteness'] == 'LOCAL_EVM_ONLY', 'Authority upgraded')
                require(result['outcome']['actual_buy_amount'] == quote['grossBuyAmount'], 'Recipient delta differs from quote')
                if exact_out:
                    require(result['quoteKind'] == 'EXACT_OUT', 'Worker used wrong target mode')
                    require(result['outcome']['actual_buy_amount'] == quote['buyAmount'], 'Actual target amount differs')
                    require(result['outcome']['actual_input_consumed'] == quote['requiredSellAmount'], 'Actual input differs')
                    require(int(result['outcome']['unused_input_budget']) + int(result['outcome']['actual_input_consumed'])
                            == int(quote['maxSellAmount']), 'Encoded maximum conservation mismatch')
                    require(result['outcome']['refund'] == '0', 'Unused budget was falsely classified as refund')
                    require(result['transaction']['data'].startswith('0x8803dbee'), 'Worker did not execute original ExactOut selector')
                    require(result['planHash'] == quote['planHash'] and result['snapshotRef'] == quote['snapshotRef'],
                            'Quote/plan/snapshot binding changed')
                    evidence_request = urllib.request.Request(info['api']+f'/internal/quotes/{quote_id}/evidence',
                        headers={'Authorization': 'Bearer '+info['token']})
                    with opener.open(evidence_request, timeout=5) as response:
                        evidence = json.load(response)
                    require(evidence['quote'] == quote and evidence['simulation_evidence'] == result,
                            'ExactOut evidence overwrote quote or omitted simulation')
                    (output/'evidence.json').write_text(json.dumps(evidence,indent=2)+'\n')
                if preparation is not None:
                    require(result['apiPreparationHash']==preparation['preparationHash'],'API preparation binding lost')
                    require(result['rpcPreparationHash']==preparation['rpcPreparation']['rpc_preparation_hash'],
                            'RPC preparation binding lost')
                    component=preparation['component']['preparation'] if exact_out else preparation['component']
                    prepared=result['preparedExecution']
                    require(prepared['preparation_hash']==component['preparation_hash'],'Original component changed')
                    require(prepared['unsigned_transaction_hash']==hashlib.sha256(bytes.fromhex(preparation['unsignedTransaction'][2:])).hexdigest(),
                            'Prepared unsigned wire changed')
                    require(prepared['simulation']==result['outcome'],'Prepared and published execution differ')
                    if exact_out:
                        require(prepared['exact_out_preparation_hash']==preparation['component']['exact_out_preparation_hash'],
                                'Outer ExactOut component changed')
                    newer_request=dict(fee_request,gas_limit='6999999')
                    status,newer=post(f'/v1/quotes/{quote_id}/prepare-evm',newer_request)
                    require(status==200 and newer['preparationHash']!=preparation['preparationHash'],'Updated preparation did not replace old wire')
                    status,replaced=post(simulate_path,None)
                    require(status==422 and replaced['error']=='EVM_PREPARATION_UNKNOWN_OR_REPLACED','Old preparation remained executable')
                report = dict(passed=True, harness_sha256=digest, actual_worker_executions=1,
                              quote_kind='EXACT_OUT' if exact_out else 'EXACT_IN', path_case=path_case, prepared_mode=prepared_mode,
                              counterfactual_coinbase_alias=native_alias, fee_model='LEGACY' if legacy else 'EIP1559',
                              gas_used=gas, effective_gas_price=str(effective), max_fee_per_gas=str(maximum),
                              actual_fee=str(gas*effective), overstatement_prevented=str(gas*(maximum-effective)),
                              publicTransactionsSubmitted=False, production_ready=False,
                              all_requested_features_complete=False,
                              artifacts={name: sha(output/name) for name in ['quote.json','simulation.json']})
                (output/'report.json').write_text(json.dumps(report,indent=2)+'\n')
                print(json.dumps(report), flush=True)
                return report
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait()


if __name__ == '__main__':
    require(len(sys.argv) == 3, 'Expected BINARY OUTPUT_DIRECTORY')
    run(Path(sys.argv[1]), Path(sys.argv[2]))

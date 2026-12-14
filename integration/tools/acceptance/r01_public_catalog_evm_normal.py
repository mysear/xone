#!/usr/bin/env python3
"""Fixed EVM deployments: MPT original getter VM -> normal Go -> normal Router.

Configuration carries identities and limits only. No typed baseline/state enters
normal binaries. Original sealed v2/v3 inputs remain unchanged.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import time
from urllib.parse import urlsplit
sys.path.insert(0,str(Path(__file__).resolve().parent))
from r01_public_catalog import ROOT,json_blob,load_json,read_blob,require
from r01_public_catalog_capture import reference,write_new
from r01_public_catalog_evm_process import V2_FEES,normal_profile,words,call_key,captured_calls,FixedRPC,run as normal_run
from public_evm_window import capture_quote_observations, replay_quote_observations, valid_quoter_sources
BASE=ROOT/'integration/test/source/deployment-catalog/evm-normal-v4'
IDS={'ethereum-uniswap-v2','ethereum-uniswap-v3','base-uniswap-v3','base-aerodrome-v2','base-aerodrome-slipstream','optimism-uniswap-v3','polygon-uniswap-v3','arbitrum-uniswap-v3'}
GETTER_IDS=IDS|{'ethereum-uniswap-v2-dai-weth','optimism-velodrome-v2','bsc-pancake-v2','bsc-pancake-v3','avalanche-uniswap-v3','avalanche-lfj-v21'}

def validate_probe(probe):
    require(probe['passed'] is True and not probe['missing'] and probe['calls'],'NORMAL_GETTER_PROOF_INCOMPLETE')
    for c in probe['calls']:
        require(c.get('error') is None and c['all_code_and_storage_MPT_bound'] is True and c['steps']>0,'NORMAL_GETTER_MPT_EXECUTION_REQUIRED')
        require(not c.get('forbidden',[]),'NORMAL_GETTER_PERSISTENT_WRITE')

def pool_config(row,probe):
    pool=row['pool'];successful=[c for c in probe['calls'] if c['error'] is None];require(successful and all(c['all_code_and_storage_MPT_bound'] and c['steps']>0 for c in successful),'NORMAL_CONFIG_GETTERS_UNPROVEN');calls={call_key(c['to'],c['data']):c['value'] for c in successful}
    def value(a,d):return calls[call_key(a,d)]
    if row['protocol'] == 'lfj-liquidity-book':
        token0 = '0x' + value(pool, '0x05e8746d')[-40:]
        token1 = '0x' + value(pool, '0xda10610c')[-40:]
        require('0x' + value(pool, '0x88cc58e4')[-40:] == row['factory'], 'NORMAL_LFJ_FACTORY')
        return {
            'id':pool, 'protocol':'lfj-lb-v21', 'token0':token0, 'token1':token1,
            'program_id':'', 'accounts':[], 'fee_numerator':0, 'fee_denominator':10**18,
            'lfj':{
                'expected_code_sha256':row['pool_runtime_sha256'],
                'expected_implementation':row['implementation_address'],
                'expected_implementation_code_sha256':row['implementation_runtime_sha256'],
                'expected_factory':row['factory'],
                'expected_factory_code_sha256':row['factory_runtime_sha256'],
                'expected_token0_code_sha256':row['token_runtime_sha256'][token0],
                'expected_token1_code_sha256':row['token_runtime_sha256'][token1],
                'bin_step':words(value(pool, '0x17f11ecc'))[0],
                'token_policy':'standard', 'max_bins':4096, 'max_steps':8192,
            },
        }
    token0='0x'+value(pool,'0x0dfe1681')[-40:];token1='0x'+value(pool,'0xd21220a7')[-40:]
    cfg={'id':pool,'protocol':normal_profile(row['protocol']),'token0':token0,'token1':token1,'program_id':'','accounts':[]};identity={'expected_factory':row['factory'],'expected_code_sha256':row['pool_runtime_sha256']}
    if row['id'] == 'bsc-pancake-v3':
        def address(a, d):
            return '0x' + value(a, d)[-40:]
        lm = address(pool, '0x540d4918')
        chef = address(lm, '0x575a86b2')
        code = row['runtime_sha256']
        require(address(pool, '0xc45a0155') == row['factory'], 'NORMAL_BSC_PANCAKE_FACTORY')
        predecessors = [address(lm, d) for d in ('0xac1f40e1','0xb77efe0f','0x4e8845e0')]
        ledger = identity | {
            'expected_factory_code_sha256':row['factory_runtime_sha256'],
            'expected_lm_pool':lm, 'expected_lm_pool_code_sha256':code[lm],
            'expected_master_chef':chef, 'expected_master_chef_code_sha256':code[chef],
            'expected_cake':address(chef,'0x4ca6ef28'), 'expected_weth':address(chef,'0xad5c4648'),
            'expected_position_manager':address(chef,'0xb44a2722'),
            'expected_token0_code_sha256':code[token0], 'expected_token1_code_sha256':code[token1],
            'token_policy':'standard', 'tick_word_radius':0, 'max_initialized_ticks':256,
            'max_steps':8192, 'max_observations':4096,
        }
        cfg.update(protocol='pancake-v3-bsc-lm-v4',
                   fee_numerator=words(value(pool,'0xddca3f43'))[0], fee_denominator=10**6,
                   pancake_bsc_lm={'ledger':ledger, 'predecessors':[
                       {'address':a, 'code_sha256':code[a]} for a in predecessors
                   ]})
    elif row['protocol'] in V2_FEES:
        require('0x' + value(pool, '0xc45a0155')[-40:] == row['factory'], 'NORMAL_V2_FACTORY')
        fee, denominator = V2_FEES[row['protocol']]
        cfg.update(fee_numerator=fee, fee_denominator=denominator, v2=identity)
    elif row['protocol'] in ('aerodrome-v2', 'velodrome-v2'):
        meta = words(value(pool, '0x392f37e9'))
        require(len(meta) == 7 and meta[4] in (0, 1), 'NORMAL_SOLIDLY_METADATA')
        stable = meta[4]
        cfg['protocol'] = row['protocol'] + ('-stable' if stable else '-volatile')
        fee='0xcc56b2c5'+pool[2:].rjust(64,'0')+format(stable,'064x');cfg.update(fee_numerator=words(value(row['factory'],fee))[0],fee_denominator=10000,stable=identity|{'expected_factory_code_sha256':row['factory_runtime_sha256'],'expected_implementation':row['implementation_address'],'expected_implementation_code_sha256':row['implementation_runtime_sha256']})
    else:
        cfg.update(fee_numerator=words(value(pool,'0xddca3f43'))[0],fee_denominator=1000000,v3=identity|{'tick_word_radius':0,'max_initialized_ticks':256,'max_steps':8192})
        if row['protocol']=='aerodrome-slipstream':cfg['v3'].update(expected_factory_code_sha256=row['factory_runtime_sha256'],expected_implementation=row['implementation_address'],expected_implementation_code_sha256=row['implementation_runtime_sha256'])
    return cfg

def validate_cache(capture,probe,values=None):
    input_=json.loads(read_blob(ROOT,probe['input']));row=input_['row']
    require(capture['catalog_row']==row and capture['original_execution']==row['inputs']['execution'],'NORMAL_CACHE_REFERENCE_BINDING')
    require(capture['pool_config']==pool_config(row,probe),'NORMAL_CACHE_CONFIG_NOT_FROM_GETTERS')
    expected={call_key(c['to'],c['data']):c['value'] for c in probe['calls'] if c['error'] is None}
    require((captured_calls(capture) if values is None else values)==expected,'NORMAL_CACHE_ABI_NOT_FROM_GETTERS')
    return True

def validate_rejection(probe):
    require(probe['passed'] is False and probe['missing'] and probe['error'] and any(c['error'] for c in probe['calls']),'NORMAL_EXPECTED_REAL_GETTER_REJECTION')
    for c in probe['calls']:
        if c['error'] is None:require(c['all_code_and_storage_MPT_bound'] and c['steps']>0,'NORMAL_PARTIAL_GETTER_UNPROVEN')

def prepare(directory,probe_path,permit_getter_rejection=False):
    probe=load_json(probe_path);(validate_rejection if permit_getter_rejection else validate_probe)(probe);input_=json.loads(read_blob(ROOT,probe['input']));row=input_['row'];require(row['id'] in GETTER_IDS,'BOUNDED_GETTER_SCOPE');require(probe['id']==row['id'] and probe['anchor']==row['anchor'],'NORMAL_GETTER_FIXED_H')
    source=ROOT/row['directory'];ex=json.loads(read_blob(ROOT,row['inputs']['execution']));require(ex['anchor']['height']==row['anchor']['height'] and ex['anchor']['hash']==row['anchor']['hash'],'NORMAL_ORIGINAL_VM_ANCHOR');case=next(c for c in ex['cases'] if c['catalog_deployment_id']==row['id']);require(case['passed'] and case['pool']==row['pool'],'NORMAL_ORIGINAL_REFERENCE_POOL')
    cfg=pool_config(row,probe);require(set([cfg['token0'],cfg['token1']])==set([case['token_in'],case['token_out']]),'NORMAL_REFERENCE_TOKENS')
    raw={'schema_version':4,'source_kind':'derived-original-runtime-getter-execution-from-MPT-state; not public eth_call wire','getter_execution':reference(probe_path),'requests':[{'jsonrpc':'2.0','id':i+1,'method':'eth_call','params':[{'to':c['to'],'data':c['data']},hex(row['anchor']['height'])]} for i,c in enumerate(probe['calls'])],'response':[{'jsonrpc':'2.0','id':i+1,**({'error':{'code':-32099,'message':c['error']}} if c['error'] else {'result':c['value']})} for i,c in enumerate(probe['calls'])],'original_state_overrides':{'balance':[],'code':[],'storage':[]},'caller':probe['caller'],'caller_policy':probe['caller_policy'],'public_network_requests':0,'authority':'executed original code, every code hash/account/storage read authenticated; environment explicit'}
    batch=directory/'getter-derived-rpc.json';write_new(batch,(json.dumps(raw,indent=2)+'\n').encode())
    capture={'schema_version':4,'catalog_row':row,'original_execution':row['inputs']['execution'],'profile':cfg['protocol'],'pool_config':cfg,'public_batches':[reference(batch)],'call_count':len({call_key(c['to'],c['data']) for c in probe['calls'] if c['error'] is None}),'additional_eth_call_results_MPT_proven':not permit_getter_rejection,'getter_execution':reference(probe_path),'normal_parser_typed_baseline_injected':False,'qualification_authority':'must rerun getter original VM and normal binaries; saved flags alone do not qualify'}
    if cfg['protocol'] == 'lfj-lb-v21':
        capture['bin_traversal_policy'] = 'all nonempty bins in both traversal directions, with original reserve and share getters'
    elif 'v3' in cfg or 'pancake_bsc_lm' in cfg:
        capture['tick_window_policy'] = 'one complete current bitmap word; every initialized tick in that word, no inferred zero liquidity outside window'
    write_new(directory/'capture.json',(json.dumps(capture,indent=2)+'\n').encode());return capture

class StageFixedRPC(FixedRPC):
    def __init__(self,source,calls,refs,directory,validated_storage):
        super().__init__(source,calls,refs);self.extra_receipts={};self.failure_calls={}
        capture=load_json(directory/'capture.json');probe=json.loads(read_blob(ROOT,capture['getter_execution']));self.failure_calls={call_key(c['to'],c['data']):c['error'] for c in probe['calls'] if c['error']}
        self.storage = {(r['address'], int(r['key'], 16)):r['value'] for r in validated_storage}
        for path in sorted(directory.glob('normal-auxiliary-header-*.json')):
            wire=load_json(path);block=wire.get('response',{}).get('result')
            if not block:continue
            require(wire['method']=='eth_getBlockByNumber' and wire['params']==[block['number'],False],'NORMAL_STAGE_AUX_HEADER_WIRE');require(block['number'] not in ['0x0',hex(self.height)],'NORMAL_STAGE_AUX_REPLACEMENT')
            if block['number'] == '0x1':
                require(block['parentHash'] == self.genesis['hash'], 'NORMAL_STAGE_FIRST_BLOCK_GENESIS')
            self.auxiliary_headers[block['number']]=block
        for path in sorted(directory.glob('normal-auxiliary-receipt-*.json')):
            wire=load_json(path);receipt=wire.get('response',{}).get('result')
            if not receipt:continue
            require(wire['method']=='eth_getTransactionReceipt' and wire['params']==[receipt['transactionHash']],'NORMAL_STAGE_AUX_RECEIPT_WIRE');header=self.auxiliary_headers.get(receipt['blockNumber']);require(header and header['hash']==receipt['blockHash'] and receipt['transactionHash'] in header['transactions'],'NORMAL_STAGE_AUX_RECEIPT_BLOCK');self.extra_receipts[receipt['transactionHash']]=receipt
    def dispatch(self,method,params):
        if method == 'eth_getStorageAt':
            address, slot, anchor = params
            self.check_anchor(anchor)
            key = (address.lower(), int(slot, 16))
            require(key in self.storage, 'NORMAL_UNPROVEN_STORAGE')
            return self.storage[key]
        if method=='eth_call':
            self.check_anchor(params[1]);failure=self.failure_calls.get(call_key(params[0]['to'],params[0]['data']))
            if failure:raise ValueError(failure)
        if method=='eth_getTransactionReceipt' and params[0] in self.extra_receipts:return self.extra_receipts[params[0]]
        return super().dispatch(method,params)

def slipstream_exact_out_reference(row, case, getter_calls, read, *, pin_hash):
    pool, factory = row['pool'], row['factory']
    height = hex(row['anchor']['height'])
    expected_hash = row['anchor']['hash']
    anchor = dict(blockHash=expected_hash, requireCanonical=True) if pin_hash else height
    quoter = '0x254cf9e1e6e233aa1ac962cb9b05b2cfeaae15b0'
    spacing, = words(getter_calls[call_key(pool, '0xd0c93a7c')])
    require(0 < spacing < 2**23, 'NORMAL_SLIPSTREAM_TICK_SPACING')

    def check_block():
        header = read('eth_getBlockByNumber', [height, False])
        require(header['number'] == height and header['hash'] == expected_hash,
                'NORMAL_SLIPSTREAM_QUOTER_BLOCK')

    def call(address, data):
        return read('eth_call', [dict(to=address, data=data), anchor])

    require(read('eth_chainId', []) == hex(row['chain_id'])
            and read('eth_getBlockByNumber', ['0x0', False])['hash'] == row['genesis_hash'],
            'NORMAL_SLIPSTREAM_QUOTER_CHAIN')
    check_block()
    require(call(quoter, '0xc45a0155') == '0x' + factory[2:].zfill(64),
            'NORMAL_SLIPSTREAM_QUOTER_FACTORY')
    sell, buy = (case[key][2:].zfill(64) for key in ('token_in', 'token_out'))
    tokens = sell + buy
    require(call(factory, f'0x28af8d0b{tokens}{spacing:064x}') == '0x' + pool[2:].zfill(64),
            'NORMAL_SLIPSTREAM_QUOTER_POOL')
    target = int(case['actual_net_recipient'])
    def amount(selector, pair, value):
        response = call(quoter, f'{selector}{pair}{value:064x}{spacing:064x}{0:064x}')
        require(isinstance(response, str) and re.fullmatch(r'0x[0-9a-f]{256}', response)
                and int(response[:66], 16) > 0, 'NORMAL_SLIPSTREAM_QUOTER_AMOUNT')
        return int(response[:66], 16)

    forward_input = amount('0xfa6af908', tokens, target)
    reverse_output = amount('0x9e7defe6', buy + sell, target)
    reverse_input = amount('0xfa6af908', buy + sell, reverse_output)
    check_block()
    return tuple(map(str, (forward_input, reverse_output, reverse_input)))


def execute(directory,probe_path,output,parser_bin=None,router_bin=None,permit_getter_rejection=False,timeout_seconds=35,
            *, reverse_expected_amount=None, getter_timeout_seconds=180,
            check_slipstream_exact_out=False, slipstream_quoter_rpc_urls=(),
            slipstream_quoter_report=None, grid_replay=None):
    require(type(timeout_seconds) is int and 1 <= timeout_seconds <= 180,'NORMAL_PROCESS_TIMEOUT_BUDGET')
    require(type(getter_timeout_seconds) is int and 1 <= getter_timeout_seconds <= 600,
            'NORMAL_GETTER_TIMEOUT_BUDGET')
    if reverse_expected_amount is not None:
        require(isinstance(reverse_expected_amount, str) and re.fullmatch(r'[1-9][0-9]{0,77}', reverse_expected_amount)
                and int(reverse_expected_amount) < 2**256, 'NORMAL_REVERSE_EXPECTED_AMOUNT')
        require(not permit_getter_rejection, 'NORMAL_REVERSE_REQUIRES_GETTER_PROOF')
    require(directory.resolve().is_relative_to(BASE.resolve()),'OWNED_NORMAL_CASE')
    capture=prepare(directory,probe_path,permit_getter_rejection) if not (directory/'capture.json').exists() else load_json(directory/'capture.json');probe=load_json(probe_path);(validate_rejection if permit_getter_rejection else validate_probe)(probe);require(capture['getter_execution']==reference(probe_path),'NORMAL_GETTER_CACHE_BINDING')
    # Re-execute getters into a new local artifact before trusting the normal cache.
    checked = output.parent / (output.name + '-getter-recheck.json')
    command = ['node', str(ROOT / 'integration/tools/acceptance/r01_public_catalog_evm_readonly.cjs'),
               str(ROOT / probe['input']['path']), str(checked)]
    with (output.parent / (output.name + '-getter-recheck.log')).open('xb') as log:
        replay = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT, timeout=getter_timeout_seconds)
    require(replay.returncode == 0, 'NORMAL_GETTER_REEXECUTION_FAILED')
    actual = load_json(checked)
    (validate_rejection if permit_getter_rejection else validate_probe)(actual)
    storage = actual.get('storage_reads', [])
    require(actual['calls']==probe['calls'] and actual['anchor']==probe['anchor'] and storage==probe.get('storage_reads', []),'NORMAL_GETTER_REPLAY_BYTES_CHANGED');validate_cache(capture,actual)
    row=capture['catalog_row'];original=json.loads(read_blob(ROOT,capture['original_execution']));case=next(c for c in original['cases'] if c['catalog_deployment_id']==row['id']);wall_ms=int(time.time()*1000);header_ms=original['anchor']['timestamp']*1000;require(header_ms<=wall_ms+30000,'NORMAL_FUTURE_ORIGINAL_HEADER');freshness=max(60000,wall_ms-header_ms+120000)
    if check_slipstream_exact_out:
        require(row['id'] == 'base-aerodrome-slipstream' and not permit_getter_rejection,
                'NORMAL_SLIPSTREAM_EXACT_OUT_SCOPE')
    quoter_input = None
    quoter_reverse_input = None
    quoter_evidence = None
    if slipstream_quoter_rpc_urls or slipstream_quoter_report is not None:
        require(check_slipstream_exact_out and not (slipstream_quoter_rpc_urls and slipstream_quoter_report),
                'NORMAL_SLIPSTREAM_QUOTER_SCOPE')
        getter_calls = {call_key(call['to'], call['data']): call['value']
                        for call in actual['calls']}
        pin_hash = True

        def verify_quoter(read):
            return slipstream_exact_out_reference(row, case, getter_calls, read, pin_hash=pin_hash)

        if slipstream_quoter_report is not None:
            retained = load_json(slipstream_quoter_report)
            require(retained['id'] == row['id'] and retained['anchor'] == row['anchor'],
                    'NORMAL_SLIPSTREAM_QUOTER_REPORT_ANCHOR')
            quoter_evidence = json_blob(ROOT, retained['slipstream_quoter_observations'])
            pin_hash = quoter_evidence.get('hash_pinned', False)
            require(type(pin_hash) is bool, 'NORMAL_SLIPSTREAM_QUOTER_ANCHOR')
        else:
            require(valid_quoter_sources(list(slipstream_quoter_rpc_urls)),
                    'NORMAL_SLIPSTREAM_QUOTER_SOURCES')
            quoter_evidence = {
                'anchor': row['anchor'],
                'hash_pinned': pin_hash,
                'sources': [
                    dict(host=urlsplit(url).hostname, observations=capture_quote_observations(url, verify_quoter))
                    for url in slipstream_quoter_rpc_urls
                ],
            }
        sources = quoter_evidence['sources']
        require(quoter_evidence['anchor'] == row['anchor'] and isinstance(sources, list) and len(sources) == 2
                and all(isinstance(source['host'], str) and source['host'] for source in sources)
                and sources[0]['host'] != sources[1]['host'], 'NORMAL_SLIPSTREAM_QUOTER_SOURCES')
        first, second = (replay_quote_observations(source['observations'], 9, verify_quoter)
                         for source in sources)
        require(first == second, 'NORMAL_SLIPSTREAM_QUOTER_DISAGREEMENT')
        quoter_input, quoter_reverse_output, quoter_reverse_input = first
        require(reverse_expected_amount in (None, quoter_reverse_output),
                'NORMAL_SLIPSTREAM_REVERSE_REFERENCE_DISAGREEMENT')
        reverse_expected_amount = quoter_reverse_output
    result = normal_run(
        directory, output, timeout_seconds, parser_bin, router_bin,
        rpc_factory=lambda source, calls, refs: StageFixedRPC(source, calls, refs, directory, storage),
        freshness_ms=freshness, reverse_expected_amount=reverse_expected_amount,
        check_slipstream_exact_out=check_slipstream_exact_out,
        slipstream_quoter_input=quoter_input,
        slipstream_reverse_quoter_input=quoter_reverse_input,
        grid_replay=grid_replay,
    )
    q = result.get('quote', {}).get('body', {})
    gross=q.get('grossBuyAmount');quoted=result['normal_parser_router_quote_observed'];delta=int(case['recipient_after'])-int(case['recipient_before']);exact=not permit_getter_rejection and quoted and int(gross)==delta==int(case['actual_net_recipient'])
    request=result.get('quote_request',{});require(not quoted or (request['sellAmount']==case['amount_in'] and request['sellToken']==case['token_in'] and request['buyToken']==case['token_out']),'NORMAL_EXACT_INPUT_REFERENCE_BINDING')
    rejection = probe.get('normal_admission_rejection')
    if rejection and rejection not in result.get('normal_process_errors', {}).get('parser', ''):
        rejection = None
    missing_rpc = bool(result['unrecorded_rpc_requests']) and not permit_getter_rejection
    qualified = exact and not missing_rpc and not result.get('error')
    remaining = []
    if missing_rpc:
        remaining.append('NORMAL_REPLAY_UNRECORDED_RPC')
    elif rejection:
        remaining.append(rejection)
    elif not qualified:
        remaining.append(result.get('error') or 'NORMAL_PROCESS_REJECTED_OR_AMOUNT_MISMATCH')
    bound={'schema_version':4,'id':row['id'],'anchor':row['anchor'],'normal_process_report':reference(output/'report.json'),'test_process_startup_timeout_seconds':timeout_seconds,'getter_execution':reference(probe_path),'actual_getter_reexecution':reference(checked),'original_VM_reference':capture['original_execution'],'normal_quote_observed':quoted,'additional_getter_code_account_storage_MPT_bound':not permit_getter_rejection,'recorded_getter_rejection':probe['error'] if permit_getter_rejection else None,'gross_matches_original_VM_token_delta':bool(exact),'quantities':{'amount_in':case['amount_in'],'router_pool_gross':gross,'reference_recipient_token_delta':str(delta),'reference_token_out':case['token_out'],'after_chain_fees':{'available':False,'compared_with_token_delta':False,'router_estimate':q.get('netBuyAmountEstimate'),'reason':q.get('costs',{}).get('unavailableReason','native chain fees and production execution not established')}},'normal_parser_typed_baseline_injected':False,'normal_journal':'http-development','offline_freshness_policy':{'test_wall_clock_ms':wall_ms,'original_header_timestamp_ms':header_ms,'startup_and_router_max_age_ms':freshness,'age_slack_ms':120000,'original_header_timestamp_rewritten':False,'production_freshness_claimed':False},'public_writes':0,'normal_replay_public_network_requests':0,'production_Router_build_execution_verified':False,'native_SPEC3_claimed':False,'full_R01_qualified':False,'status':'QUALIFIED_FINITE_NORMAL_REFERENCE_DIFFERENTIAL' if qualified else 'NOT_QUALIFIED','remaining':remaining}
    if quoter_evidence is not None:
        path = output / 'slipstream-quoter-observations.json'
        write_new(path, (json.dumps(quoter_evidence, indent=2) + '\n').encode())
        bound['slipstream_quoter_observations'] = reference(path)
        bound['slipstream_quoter_hash_pinned'] = pin_hash
    write_new(output/'bound-report.json',(json.dumps(bound,indent=2)+'\n').encode());print(json.dumps(bound,indent=2));return bound

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--case-directory', type=Path, required=True)
    parser.add_argument('--probe', type=Path, required=True)
    parser.add_argument('--out', type=Path, required=True)
    parser.add_argument('--parser-bin', type=Path)
    parser.add_argument('--router-bin', type=Path)
    parser.add_argument('--record-getter-rejection', action='store_true')
    parser.add_argument('--timeout-seconds', type=int, default=35)
    parser.add_argument('--reverse-expected-amount', help='Expected reverse output in atomic units, for the forward output as input')
    parser.add_argument('--check-slipstream-exact-out', action='store_true',
                        help='Check the wallet-free quote against the sealed exact-input upper bound')
    quoter = parser.add_mutually_exclusive_group()
    quoter.add_argument('--slipstream-quoter-rpc-url', action='append', default=[],
                        help='Supply two Base RPC URLs for the same-block QuoterV2 comparison')
    quoter.add_argument('--slipstream-quoter-report', type=Path,
                        help='Replay the dual-source evidence from a retained bound report')
    args = parser.parse_args()
    output = args.out.resolve()
    require(output.is_relative_to((ROOT/'integration/artifacts/local').resolve()) and output.name.startswith('r01-public-'),
            'OWNED_NORMAL_OUTPUT')
    report = execute(args.case_directory.resolve(), args.probe.resolve(), output, args.parser_bin,
                     args.router_bin, args.record_getter_rejection, args.timeout_seconds,
                     reverse_expected_amount=args.reverse_expected_amount,
                     check_slipstream_exact_out=args.check_slipstream_exact_out,
                     slipstream_quoter_rpc_urls=args.slipstream_quoter_rpc_url,
                     slipstream_quoter_report=args.slipstream_quoter_report)
    if (args.reverse_expected_amount is not None or args.check_slipstream_exact_out) and report['remaining']:
        raise SystemExit(1)
if __name__=='__main__':main()
